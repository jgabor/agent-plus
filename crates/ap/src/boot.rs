//! Boots a machine: the host's side in [`boot`], and the guest's in [`init`].

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fmt;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::fs::{self, OpenOptions};
#[cfg(target_os = "macos")]
use std::io::Read;
use std::io::{self, Write};
use std::mem;
use std::os::fd::{OwnedFd, RawFd};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use guest::protocol::{
    Button, CALL_PORT, COMPUTER_PORT, Call, Computer, Driver, EXEC_PORT, KEYS_PORT, MAX_ACP,
    MAX_BODY, MAX_KEYMAP, MAX_OUTPUT, MEMORY_PORT, OPEN_PORT, PORT, Point, Start, TOOL_PORT,
    ToGuest, ToHost, frames, is_reserved,
};
#[cfg(target_os = "linux")]
use guest::{
    Channel, Event, agent,
    linux::{self, Linux},
};
use guest::{net, root, share};
use vmm::block::{Block, Disk};
use vmm::deadline::Deadline;
use vmm::fs::{Fs, Relay as ShareRelay};
use vmm::gpu::{Gpu, HEIGHT, Settle, Settling, Shared, WIDTH};
use vmm::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event as InputEvent,
    Full, Input as InputDevice, Kind, Layout, MAX_QUEUED, REL_HWHEEL, REL_WHEEL,
};
use vmm::net::Net;
use vmm::serial::Serial;
use vmm::virtio::Mem;
use vmm::vsock::{Connection, Vsock};
use vmm::{Bus, GuestMemory, Interrupt, Stop, Vm, Waker, boot as loader};

use crate::export::{self, Export};
use crate::fetch::{self, Client};
use crate::filter::Filter;
use crate::output;
use crate::store::Store;
#[cfg(target_os = "macos")]
use crate::targz::GzipReader;

mod disk;

pub use disk::Entry;
use disk::InitDisk;

/// The guest's `ap`, as a gzip file or a raw static arm64 ELF, because a Linux
/// guest can't run a Mac's. `cargo xtask run` builds and packs it first, and
/// names it in `AP_GUEST`, and so do `cargo xtask journey` and each command
/// that builds `ap` as it does. In any other build, `.cargo/config.toml` names
/// an empty file.
#[cfg(target_os = "macos")]
pub static GUEST: &[u8] = include_bytes!(env!(
    "AP_GUEST",
    "build ap for macOS in a clone of its repository, whose .cargo/config.toml sets AP_GUEST"
));

const KVM: &str = "/dev/kvm";
const INIT_PATH: &str = "/init";
/// The memory of every VM, including `ap boot`'s. SPEC.md's Run section
/// gives each run's VM 512 MiB. Claude Code 2.1.323 at its prompt left 76
/// MiB of 256 MiB available.
const MEMORY: usize = 512 << 20;
/// The memory a desktop's VM can grow to. The VMM maps all of it from the
/// start, and the guest boots with [`MEMORY`] of it, so the rest costs
/// nothing until the init adds it when the desktop starts. It ends below the
/// devices, and holds whole blocks of the kernel's 128 MiB. Chromium's need
/// isn't measured yet, so the size is a stand-in.
pub const DESKTOP_MEMORY: usize = 2 << 30;
/// Where a desktop's compositor is, in the guest. The init starts it when a
/// program first connects to the desktop's Wayland socket.
pub const COMPOSITOR: &str = "/usr/lib/ap/compositor";
const DEVICE_ADDRESS: u64 = 0xd000_0000;
const DEVICE_SIZE: u64 = 0x1000;
const LINE: u32 = 5;
/// The vsock device has the first slot, each layer's disk one after it, each
/// share's device after those, then the network device and the desktop's
/// display, keyboard, pointer, and (on arm64) virtio-mem device, if there are
/// any, each with the next interrupt line, up to the last that the kernel has.
const LAST_LINE: u32 = loader::LINES as u32 - 1;
const MAX_DEVICES: usize = (LAST_LINE - LINE) as usize;
/// arm64 Linux lacks `/sys/devices/system/memory/probe`, so an arm64 desktop
/// guest uses a virtio-mem device to grow its memory on demand.
const USES_VIRTIO_MEM: bool = cfg!(target_arch = "aarch64");
/// How many virtio devices a desktop adds: display, keyboard, pointer, and on
/// arm64 a virtio-mem device.
const DESKTOP_DEVICES: usize = if USES_VIRTIO_MEM { 4 } else { 3 };
/// The disk that holds the init, in a slot of its own before the others. Its
/// line is a PC's second serial port's, which no machine has. Line 4 is the
/// console's.
pub const INIT_DEVICE: loader::Device = loader::Device {
    address: DEVICE_ADDRESS - DEVICE_SIZE,
    line: 3,
};
/// How much of the init the guest reads around what it runs of it. It is the
/// least that Linux reads, and an idle run holds little else of the init.
const INIT_READ_AHEAD: u32 = 128 << 10;
/// How much of a layer the guest reads around what a program touches of it. A
/// harness is most of its layer, and keeps what was read in the guest's
/// memory. This was measured with Claude Code, Codex, Antigravity, and
/// OpenCode at their first screens. With 8 MiB, a run held up to 136 MiB more.
/// It started no faster when the host had the layer in its page cache, and a
/// median of 82 ms faster when it didn't. With 128 KiB, a run held 19 to 34 MiB
/// less, and took a median of 107 ms more to start from a layer that the host
/// had to read.
const LAYER_READ_AHEAD: u32 = 256 << 10;
/// What `ap` tells the kernel of every machine: to start [`INIT_PATH`] from
/// its first disk, which is [`INIT_DEVICE`], because it finds them in order.
pub const ARGUMENTS: &str = "root=/dev/vda rootfstype=erofs init=/init";
const GUEST_CID: u64 = 3;
#[cfg(target_os = "linux")]
const RELEASE_FILE: &str = "/proc/sys/kernel/osrelease";
const HEADER_SIZE: usize = 4;

const TIMED_OUT_STATUS: u8 = 124;
const FAILED_STATUS: u8 = 125;

const ELF_MAGIC: &[u8] = b"\x7fELF";
const PT_INTERP: u32 = 3;
const PROGRAM_HEADER_MIN: usize = 56;
#[cfg(target_os = "macos")]
const EM_AARCH64: u16 = 183;

/// How long a request to open a URL, or for a computer-use tool, may take to
/// arrive whole, from when the guest opens its connection. The vsock device
/// holds a whole frame until the host reads it, so only a guest that stops
/// sending one takes longer.
const ARRIVAL: Duration = Duration::from_secs(5);
/// How long the guest may take to read the answer to a computer-use request,
/// from when the host starts to send it. The vsock device takes a short
/// answer whole, so only a long screenshot waits for a guest that may still
/// read.
const DELIVERY: Duration = Duration::from_secs(5);
/// How many frames of output may wait for the user's terminal. Past this the
/// guest waits too, so a slow reader can't fill the host's memory.
const OUTPUT_WINDOW: usize = 16;
/// How many bytes of keys and resizes, or of a session's messages, may wait
/// for the guest. Past this the sender waits too.
const INPUT_WINDOW: usize = 64 << 10;
/// How many messages of a command beside the harness may be on their way to
/// `ap exec`. Past this, only that command waits.
pub const EXEC_WINDOW: usize = 8;

/// What the guest reports while it runs.
pub enum Report<'a> {
    /// The init is up, on a kernel with this release.
    Ready(&'a str),
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
    /// What the guest reports about the command beside the harness that has
    /// this id.
    Exec(u32, &'a ToHost),
    /// The guest took one more message for the command with this id.
    ExecTook(u32),
    /// A program in the guest asks to open this URL. The guest chose every
    /// byte.
    Open(&'a [u8]),
    /// A program in the guest calls an agent, as the call with this id,
    /// which [`Input::answer_call`] answers, or with `None`, gave up on that
    /// call. The guest chose every byte of the call.
    Call(u32, &'a Option<Call>),
}

/// What a machine hands on from its guest: a report, or one of a harness's
/// ACP messages, from its session or from the file that it keeps one in, or
/// in a session, its reported model, as the guest sent it. Only a run's
/// machine runs a harness, so only [`boot_agent`] and [`boot_session`] hand
/// on more than reports.
pub enum FromGuest<'a> {
    Report(Report<'a>),
    Acp(&'a [u8]),
    /// The guest left out something of the harness's session file.
    LeftOut,
    /// The model that a session's harness reported as the session started.
    /// The guest chose every byte.
    Model(&'a [u8]),
}

/// What a machine boots.
pub struct Guest<'a> {
    /// An uncompressed `vmlinux`. One the machine owns is freed once it is
    /// in guest memory.
    pub kernel: Cow<'a, [u8]>,
    /// A static program, which runs as `/init`. The guest reads it as it runs.
    pub init: Box<dyn Disk>,
    /// More files for the init's disk.
    pub files: &'a [Entry<'a>],
    /// An agent's layers, bottom first. With any, the guest's root is these
    /// layers stacked under a writable layer that ends with the machine.
    pub layers: Vec<Layer>,
    /// What to ask of the init once it is ready. Without a request, the
    /// machine powers off as soon as the init reports.
    pub request: Option<ToGuest>,
    /// When the guest must have powered off. It counts no time that this
    /// process spends stopped.
    pub deadline: Deadline,
    /// Whether this process confines itself before the guest's first
    /// instruction. It stays confined for the rest of its life, so only a
    /// process that has done all its host work may ask.
    pub confine: bool,
    /// What another thread sends the guest's harness while it runs.
    pub input: Option<&'a Input>,
}

/// The shares a machine gets, served by the share servers these sockets
/// reach. The guest finds each one by the tag that [`share::tag`] gives
/// its place.
pub struct Shares {
    /// The VMM's end of each share server's socket.
    pub sockets: Vec<OwnedFd>,
    /// For each share, in share order, the index in `sockets` of the server
    /// that serves it. A server numbers its shares in the same order.
    pub serving: Vec<usize>,
}

/// What a run gets while it runs, sent from a thread other than the vCPU's.
/// Keys and resizes for a harness in a terminal go on a connection of their
/// own. A session's messages go where a stop does, in the order sent. A stop
/// reaches the guest after the request that started the harness.
/// The commands beside the harness come with their input. Events for the
/// desktop's keyboard and pointer go to those devices.
pub struct Input {
    /// A stop for the init, or a session's messages, not yet handed to the
    /// vsock device.
    stops: Mutex<Vec<u8>>,
    /// Keys and resizes, not yet handed to the vsock device.
    keys: Mutex<Vec<u8>>,
    room: Condvar,
    waker: Arc<Waker>,
    /// The descriptors the sender reads its input from. A confined process
    /// may read these, and no others.
    sources: [RawFd; 2],
    /// The commands beside the harness, by the id `ap run` gave each.
    execs: Mutex<BTreeMap<u32, Exec>>,
    /// Events for the desktop's devices, not yet handed to them.
    events: Mutex<Waiting>,
    keymap: Mutex<Kept>,
    /// The answers to the guest's calls of agents, by the id of each call,
    /// not yet handed to the vsock device.
    answers: Mutex<BTreeMap<u32, Vec<u8>>>,
}

/// The keyboard layout the desktop was last given.
#[derive(Default)]
struct Kept {
    /// The keymap last queued, as XKB text, when it is UTF-8.
    keymap: Option<String>,
    /// The layout of it last selected, by its index from 0.
    index: u32,
    /// That layout, which computer use types in.
    layout: Arc<Layout>,
}

/// Sequences of events that wait for the desktop's devices, in order, each
/// with the device that reports it as one.
#[derive(Default)]
struct Waiting(Vec<(Kind, Vec<InputEvent>)>);

impl Waiting {
    /// How many events the devices hold for these, with a report for each
    /// sequence.
    fn room_taken(&self) -> usize {
        self.0.iter().map(|(_, events)| events.len() + 1).sum()
    }

    fn has_room(&self, events: &[InputEvent]) -> bool {
        self.room_taken() + events.len() < MAX_QUEUED
    }

    /// Adds `events` for `device`. Without room for them, positions that the
    /// pointer has moved on from make it, the latest first, and what still
    /// doesn't fit is dropped whole. What the guest would be wrong about from
    /// then on is added all the same: where the pointer is, and that a key or
    /// a button is let go of. That stays bounded, because a position takes the
    /// place of the one before it, and a second release changes nothing.
    fn push(&mut self, device: Kind, events: &[InputEvent]) {
        // No device ever takes these as one.
        if events.len() >= MAX_QUEUED {
            return;
        }
        while !self.has_room(events) && self.pass_over(device, events) {}
        if self.has_room(events) || self.is_news(device, events) {
            self.0.push((device, events.to_vec()));
        }
    }

    /// Takes out the latest position that another directly follows on the
    /// pointer, once `events` for `device` come. False if there is none.
    fn pass_over(&mut self, device: Kind, events: &[InputEvent]) -> bool {
        let mut followed = is_position(device, events);
        for at in (0..self.0.len()).rev() {
            let (device, events) = &self.0[at];
            if *device != Kind::Pointer {
                continue;
            }
            let position = is_position(*device, events);
            if position && followed {
                self.0.remove(at);
                return true;
            }
            followed = position;
        }
        false
    }

    /// Whether `events` for `device` are a position, or the release of a key
    /// or a button that isn't the last thing waiting for it already.
    fn is_news(&self, device: Kind, events: &[InputEvent]) -> bool {
        let [release @ InputEvent { value: 0, .. }] = events else {
            return is_position(device, events);
        };
        let mut waiting = (self.0.iter().rev())
            .filter(|(kind, _)| *kind == device)
            .flat_map(|(_, events)| events.iter().rev());
        let last = waiting.find(|event| (event.kind, event.code) == (release.kind, release.code));
        release.kind == EV_KEY && last != Some(release)
    }
}

/// Whether `events` for `device` move the pointer to a position, and do
/// nothing else.
fn is_position(device: Kind, events: &[InputEvent]) -> bool {
    device == Kind::Pointer
        && matches!(
            events,
            [
                InputEvent {
                    kind: EV_ABS,
                    code: ABS_X,
                    ..
                },
                InputEvent {
                    kind: EV_ABS,
                    code: ABS_Y,
                    ..
                },
            ]
        )
}

/// A command beside the harness, until it ends.
#[derive(Default)]
struct Exec {
    /// Whether it is a [`ToGuest::Tool`] in place of a command.
    tool: bool,
    /// Frames for the guest, the request first, not yet handed to the vsock
    /// device. The sender holds back what it sends, so this stays small.
    frames: VecDeque<Vec<u8>>,
    /// How many messages of its output are on their way to `ap exec`.
    unread: usize,
    /// The guest said how it ended.
    ended: bool,
    /// `ap exec` is gone.
    hung_up: bool,
}

impl Input {
    /// Input that the sender reads from `sources`.
    pub fn new(sources: [RawFd; 2]) -> Input {
        Input {
            stops: Mutex::new(Vec::new()),
            keys: Mutex::new(Vec::new()),
            room: Condvar::new(),
            waker: Arc::default(),
            sources,
            execs: Mutex::new(BTreeMap::new()),
            events: Mutex::default(),
            keymap: Mutex::default(),
            answers: Mutex::default(),
        }
    }

    /// Answers the call of an agent that has this id, as [`Report::Call`]
    /// reported it, with `frames`, which the guest gets before the call's
    /// connection closes. An answer to a call whose connection has gone is
    /// dropped.
    pub fn answer_call(&self, id: u32, frames: &[u8]) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        answers.insert(id, frames.to_vec());
        drop(answers);
        self.waker.wake();
    }

    /// The answers given since the last time, which the machine takes.
    fn answers(&self) -> BTreeMap<u32, Vec<u8>> {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        mem::take(&mut answers)
    }

    /// Queues `events` for the desktop's keyboard or pointer, which reports
    /// them to the guest as one. They wait while the device has no room, as
    /// [`InputDevice::send`] says, and [`Waiting::push`] says which are
    /// dropped once too many wait. A machine with no desktop drops them all.
    pub fn send_events(&self, device: Kind, events: &[InputEvent]) {
        let mut queued = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        queued.push(device, events);
        drop(queued);
        self.waker.wake();
    }

    /// Queues `message` for the command beside the harness that has this id.
    /// An [`ToGuest::Exec`] starts that command, or a [`ToGuest::Connect`] a
    /// connection or a [`ToGuest::Tool`] a tool in its place, and nothing else
    /// reaches one that hasn't started or has ended.
    pub fn send_exec(&self, id: u32, message: &ToGuest) -> Result<(), Error> {
        let mut frame = Vec::new();
        message
            .write(&mut frame)
            .map_err(|error| Error::Failed(format!("can't send to the command: {error:?}")))?;
        let mut execs = self.execs();
        match (message, execs.get_mut(&id)) {
            (ToGuest::Exec(_) | ToGuest::Connect(_) | ToGuest::Tool(_), None) => {
                let exec = Exec {
                    tool: matches!(message, ToGuest::Tool(_)),
                    frames: VecDeque::from([frame]),
                    ..Exec::default()
                };
                execs.insert(id, exec);
            }
            (ToGuest::Exec(_) | ToGuest::Connect(_) | ToGuest::Tool(_), Some(_)) | (_, None) => {
                return Ok(());
            }
            (_, Some(exec)) if exec.ended => return Ok(()),
            (_, Some(exec)) => exec.frames.push_back(frame),
        }
        drop(execs);
        self.waker.wake();
        Ok(())
    }

    /// Says that `ap exec` has written one more message of the command with
    /// this id.
    pub fn exec_taken(&self, id: u32) {
        if let Some(exec) = self.execs().get_mut(&id) {
            exec.unread = exec.unread.saturating_sub(1);
        }
        self.waker.wake();
    }

    /// Says that the `ap exec` of the command with this id is gone, so the
    /// command's connection is reset.
    pub fn exec_hung_up(&self, id: u32) {
        if let Some(exec) = self.execs().get_mut(&id) {
            exec.hung_up = true;
        }
        self.waker.wake();
    }

    fn execs(&self) -> MutexGuard<'_, BTreeMap<u32, Exec>> {
        self.execs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a key or a resize for the harness's terminal, and waits while
    /// too much is queued already, so the harness's pace holds back the
    /// sender.
    pub fn send(&self, message: &ToGuest) -> Result<(), Error> {
        self.queue(&self.keys, message)
    }

    /// Queues one of a session's ACP messages for the harness, after any
    /// sent before it, and waits while too much waits already, as
    /// [`Input::send`] does, so the guest's pace holds back the sender. A
    /// stop waits for none of this, though it reaches the guest after what
    /// is queued.
    pub fn send_acp(&self, message: &[u8]) -> Result<(), Error> {
        self.queue(&self.stops, &ToGuest::Acp(message.to_vec()))
    }

    /// Queues `message` on `queue`, once `queue` holds less than
    /// [`INPUT_WINDOW`].
    fn queue(&self, queue: &Mutex<Vec<u8>>, message: &ToGuest) -> Result<(), Error> {
        let mut frame = Vec::new();
        message
            .write(&mut frame)
            .map_err(|error| Error::Failed(format!("can't send input: {error:?}")))?;
        let mut queued = lock(queue);
        while queued.len() >= INPUT_WINDOW {
            queued = self
                .room
                .wait(queued)
                .unwrap_or_else(PoisonError::into_inner);
        }
        queued.extend_from_slice(&frame);
        drop(queued);
        self.waker.wake();
        Ok(())
    }

    /// Queues a request to send the harness `SIGTERM`. It waits for no
    /// key, so it reaches a harness that has stopped reading them.
    pub fn terminate(&self) -> Result<(), Error> {
        self.stop(&[ToGuest::Terminate])
    }

    /// Queues a request to open the desktop's display, which starts the
    /// desktop if it isn't running. It goes where a stop does, and waits
    /// for nothing.
    pub fn open_display(&self) -> Result<(), Error> {
        self.stop(&[ToGuest::OpenDisplay])
    }

    /// Queues your keyboard layout's keymap for the desktop, as XKB text
    /// of at most [`MAX_KEYMAP`] bytes, in parts, or its default layout
    /// for an empty one. A keymap starts at its first layout, unless the
    /// desktop has the same one already, which changes nothing, because a
    /// window sends its own again and again. It goes where a stop does, and
    /// waits for nothing. Computer use types in that layout from then on,
    /// or in the default layout if [`Layout::from_keymap`] finds none in it.
    pub fn keymap(&self, keymap: &[u8]) -> Result<(), Error> {
        if keymap.len() > MAX_KEYMAP {
            let len = keymap.len();
            return Err(Error::Failed(format!(
                "a keymap of {len} bytes is too large"
            )));
        }
        let mut kept = self.kept();
        if (kept.keymap.as_deref()).is_some_and(|kept| kept.as_bytes() == keymap) {
            return Ok(());
        }
        let parts = keymap.chunks(MAX_OUTPUT).chain([&[][..]]);
        let messages: Vec<ToGuest> = parts.map(|part| ToGuest::Keymap(part.to_vec())).collect();
        let text = String::from_utf8(keymap.to_vec()).ok();
        let layout = text
            .as_deref()
            .and_then(|text| Layout::from_keymap(text, 0));
        *kept = Kept {
            keymap: text,
            index: 0,
            layout: Arc::new(layout.unwrap_or_default()),
        };
        // Queued while it is held, so that the guest gets keymaps and
        // layouts in the order computer use takes them.
        self.stop(&messages)
    }

    /// Queues a request to select the layout at `index`, from 0, of the
    /// keymap last queued, and to lock the modifiers of `locked`, a mask of
    /// the keymap's, as your session has them. It goes each time, because a
    /// key that computer use presses can change a lock too. It goes where a
    /// stop does, and waits for nothing. Computer use types in that layout
    /// from then on, as [`Input::keymap`] says.
    pub fn select_layout(&self, index: u32, locked: u32) -> Result<(), Error> {
        let mut kept = self.kept();
        if index != kept.index {
            let layout = (kept.keymap.as_deref()).and_then(|text| Layout::from_keymap(text, index));
            kept.index = index;
            kept.layout = Arc::new(layout.unwrap_or_default());
        }
        self.stop(&[ToGuest::Layout { index, locked }])
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.keymap.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The keyboard layout that computer use types in.
    fn layout(&self) -> Arc<Layout> {
        Arc::clone(&self.kept().layout)
    }

    /// Queues `messages` where a stop goes, together.
    fn stop(&self, messages: &[ToGuest]) -> Result<(), Error> {
        let mut stops = lock(&self.stops);
        for message in messages {
            message
                .write(&mut *stops)
                .map_err(|error| Error::Failed(format!("can't send the stop: {error:?}")))?;
        }
        drop(stops);
        self.waker.wake();
        Ok(())
    }
}

/// A window shows a desktop whose input this is.
#[cfg(target_os = "linux")]
impl crate::window::Desktop for Arc<Input> {
    fn open_display(&self) {
        // A message that can't be written is one the protocol has no frame
        // for, and the window shows the screen all the same.
        let _ = Input::open_display(self);
    }

    fn keymap(&self, keymap: &[u8]) {
        let _ = Input::keymap(self, keymap);
    }

    fn select_layout(&self, index: u32, locked: u32) {
        let _ = Input::select_layout(self, index, locked);
    }

    fn send(&self, device: Kind, events: &[InputEvent]) {
        self.send_events(device, events);
    }
}

fn lock(queue: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One of an agent's layers, served to the guest as a read-only disk.
pub struct Layer {
    /// The SHA-256 of the layer's content, which names it to the guest.
    pub digest: String,
    /// The layer's EROFS image, which the guest reads as it needs it.
    pub disk: Box<dyn Disk>,
}

/// Why a machine didn't boot and power off cleanly.
#[derive(Debug)]
pub enum Error {
    /// This `ap` can't run as the guest's init.
    DynamicallyLinked,
    /// This `ap` was built for a Mac, with no guest inside.
    NoGuest,
    /// `/dev/kvm` can't be opened.
    Kvm(io::Error),
    /// The guest was still running when the timeout passed.
    TimedOut,
    /// Anything else, described for the user.
    Failed(String),
}

impl Error {
    /// The status `ap` exits with.
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::TimedOut => TIMED_OUT_STATUS,
            _ => FAILED_STATUS,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::DynamicallyLinked => write!(
                f,
                "this ap is dynamically linked, so it can't run as the guest's init; \
                 build it with `--target x86_64-unknown-linux-musl`"
            ),
            Error::NoGuest => write!(
                f,
                "this ap was built with no guest inside, so it can't start a VM; \
                 build the guest ap for `aarch64-unknown-linux-musl` and pass it \
                 in `AP_GUEST` when building ap, or run it through `cargo xtask run`"
            ),
            Error::Kvm(error) => write!(f, "can't open {KVM}: {error}"),
            Error::TimedOut => write!(f, "the guest didn't finish before the timeout"),
            Error::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Whether a process with this PID and `argv[0]` is the guest's init.
pub fn is_init(pid: u32, program: Option<&OsStr>) -> bool {
    pid == 1 && program == Some(OsStr::new(INIT_PATH))
}

/// Whether the file that starts with these bytes is an ELF program the kernel
/// can start with nothing else in the guest. A dynamic program names its
/// loader in a `PT_INTERP` header.
pub fn is_static(file: &[u8]) -> bool {
    interpreter_free(file).unwrap_or(false)
}

fn interpreter_free(file: &[u8]) -> Option<bool> {
    if !file.starts_with(ELF_MAGIC) {
        return None;
    }
    let offset = u64::from_le_bytes(file.get(32..40)?.try_into().ok()?) as usize;
    let size = u16::from_le_bytes(file.get(54..56)?.try_into().ok()?) as usize;
    let count = u16::from_le_bytes(file.get(56..58)?.try_into().ok()?) as usize;
    if size < PROGRAM_HEADER_MIN {
        return None;
    }
    for index in 0..count {
        let start = offset.checked_add(index.checked_mul(size)?)?;
        let header = file.get(start..start.checked_add(size)?)?;
        if u32::from_le_bytes(header.get(..4)?.try_into().ok()?) == PT_INTERP {
            return Some(false);
        }
    }
    Some(true)
}

/// The program that runs as the guest's init, which is this one.
#[cfg(target_os = "linux")]
fn guest_init(export: Option<&Export>) -> Result<Box<dyn Disk>, Error> {
    // First, because what the rest says to do doesn't help on such a host.
    vmm::supported().map_err(|error| failed("can't start the VM", error))?;
    let unreadable = |error| failed("can't read ap itself", error);
    let init: Box<dyn Disk> = match export {
        Some(export) => Box::new(export.ap().map_err(unreadable)?),
        None => Box::new(File::open("/proc/self/exe").map_err(unreadable)?),
    };
    // A linker puts the program headers right after the file's own.
    let mut headers = [0; 4096];
    init.read_at(&mut headers, 0).map_err(unreadable)?;
    if !is_static(&headers) {
        return Err(Error::DynamicallyLinked);
    }
    Ok(init)
}

/// The program that runs as the guest's init, which this one has inside.
#[cfg(target_os = "macos")]
fn guest_init(_: Option<&Export>) -> Result<Box<dyn Disk>, Error> {
    Ok(Box::new(unpack_guest(GUEST)?))
}

/// Unpacks `guest`, which is [`GUEST`] as a gzip-compressed or raw static
/// arm64 ELF, or empty in an `ap` that was built without it.
#[cfg(target_os = "macos")]
pub fn unpack_guest(guest: &[u8]) -> Result<Vec<u8>, Error> {
    if guest.is_empty() {
        return Err(Error::NoGuest);
    }
    let init = if guest.starts_with(ELF_MAGIC) {
        guest.to_vec()
    } else {
        let mut init = Vec::new();
        GzipReader::new(guest)
            .and_then(|mut reader| reader.read_to_end(&mut init))
            .map_err(|error| failed("can't unpack the guest's ap", error))?;
        init
    };
    if !is_static(&init) || init.get(18..20) != Some(&EM_AARCH64.to_le_bytes()) {
        return Err(Error::Failed(
            "the guest's ap isn't a static aarch64 Linux binary; \
             build it with `--target aarch64-unknown-linux-musl` \
             and pass it in `AP_GUEST`"
                .to_string(),
        ));
    }
    Ok(init)
}

/// Checks that this host lets `ap` start a VM, before it fetches anything.
#[cfg(target_os = "linux")]
fn check_host() -> Result<(), Error> {
    check_kvm(Path::new(KVM))
}

/// Checks that this host lets `ap` start a VM, before it fetches anything.
/// Only starting one tells, so this starts a VM with nothing in it.
#[cfg(target_os = "macos")]
fn check_host() -> Result<(), Error> {
    GuestMemory::new(1 << 20)
        .and_then(Vm::new)
        .map(drop)
        .map_err(|error| failed("can't start the VM", error))
}

/// Checks that this device can be opened for reading and writing, as a VM
/// needs.
pub fn check_kvm(device: &Path) -> Result<(), Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .map(drop)
        .map_err(Error::Kvm)
}

/// `ap boot`: the pinned kernel, with this program as its init. With no
/// command it prints the guest's kernel release as soon as the init reports
/// it, and returns 0. With one it relays the command's output, filtered, and
/// returns its status.
pub fn boot_bare(timeout: Duration, command: &[Vec<u8>]) -> Result<u8, Error> {
    let request = bare_request(command);
    let print = bare_output(request.is_none(), output::stdout(), output::stderr());
    let devices = Devices {
        layers: Vec::new(),
        shares: None,
        link: None,
        desktop: None,
        calls: false,
    };
    relayed(timeout, devices, request, None, reports(print), || {})
}

/// What `ap boot` asks of the init: to run `command`, if there is one.
fn bare_request(command: &[Vec<u8>]) -> Option<ToGuest> {
    (!command.is_empty()).then(|| ToGuest::Run {
        argv: command.to_vec(),
    })
}

/// Writes what the guest reports for `ap boot`: the kernel release, if
/// `print_release`, and the command's output, filtered.
fn bare_output(
    print_release: bool,
    mut stdout: impl Write + Send + 'static,
    mut stderr: impl Write + Send + 'static,
) -> impl FnMut(Report) + Send + 'static {
    let mut stdout_filter = Filter::default();
    let mut stderr_filter = Filter::default();
    // Write errors are ignored: a reader that went away shouldn't change what
    // the guest's command does or how it ends.
    move |report: Report| match report {
        Report::Ready(release) if print_release => {
            let _ = writeln!(stdout, "{release}");
        }
        Report::Ready(_) => {}
        Report::Stdout(bytes) => {
            let _ = stdout.write_all(&stdout_filter.push(bytes));
            let _ = stdout.flush();
        }
        Report::Stderr(bytes) => {
            let _ = stderr.write_all(&stderr_filter.push(bytes));
        }
        // `ap boot` has no harness, so nothing asks to open a URL or calls
        // an agent.
        Report::Exec(..) | Report::ExecTook(_) | Report::Open(_) | Report::Call(..) => {}
    }
}

/// The guest's request to start the harness that `start` says, in a
/// session that `driver` runs if it has one.
pub(crate) fn request((start, driver): (Start, Option<Driver>)) -> ToGuest {
    match driver {
        None => ToGuest::Start(start),
        Some(driver) => ToGuest::Session(start, driver),
    }
}

/// A run's machine: the agent's layers and `shares`, and a network device
/// on `link`, as [`boot_linked`] takes it, and a desktop if it has
/// `desktop`, as [`boot_desktop`] does, whose init is told that the agent
/// may call an agent if `calls`, with its harness started as `start` says,
/// in a session that `driver` runs if it has one, and sent `input` while it
/// runs. It hands what the guest sends to `output`, the harness's output
/// unfiltered, on a thread of its own, and returns the harness's status. It
/// calls `off` once the VM is off, before it waits for `output` to take the
/// rest.
#[expect(clippy::too_many_arguments, reason = "each is one part of the run")]
pub(crate) fn boot_agent(
    timeout: Duration,
    layers: Vec<Layer>,
    shares: Option<Shares>,
    link: OwnedFd,
    (desktop, calls): (Option<Desktop>, bool),
    (start, driver): (Start, Option<Driver>),
    input: Option<&Input>,
    output: impl FnMut(FromGuest) + Send + 'static,
    off: impl FnOnce(),
) -> Result<u8, Error> {
    let request = Some(request((start, driver)));
    let devices = Devices {
        layers,
        shares,
        link: Some(link),
        desktop,
        calls,
    };
    relayed(timeout, devices, request, input, output, off)
}

/// A run's desktop, which shares its screen through `shared`, if it has
/// one, for a window to show.
pub struct Desktop {
    pub shared: Option<Shared>,
}

/// What a machine gets beside its kernel and init, and whether its init is
/// told that the agent may call an agent.
struct Devices {
    layers: Vec<Layer>,
    shares: Option<Shares>,
    link: Option<OwnedFd>,
    desktop: Option<Desktop>,
    calls: bool,
}

/// The pinned kernel, which an export brings, and any other `ap` downloads
/// unless the store has it.
fn guest_kernel(export: Option<&Export>) -> Result<Vec<u8>, Error> {
    if let Some(export) = export {
        return export.kernel().map_err(unusable);
    }
    let store = Store::from_env().map_err(|error| failed("can't find the store", error))?;
    let path = fetch::fetch(&store, &Client::new(), &fetch::kernel())
        .map_err(|error| failed("can't get the kernel", error))?;
    fs::read(path).map_err(|error| failed("can't read the kernel", error))
}

/// The error of an export that can't be read, which says what is wrong.
fn unusable(error: io::Error) -> Error {
    Error::Failed(error.to_string())
}

/// Boots the pinned kernel with [`guest_init`], and relays what the guest
/// reports to `output`. It calls `off` as [`boot_agent`] does.
fn relayed(
    timeout: Duration,
    devices: Devices,
    request: Option<ToGuest>,
    input: Option<&Input>,
    output: impl FnMut(FromGuest) + Send + 'static,
    off: impl FnOnce(),
) -> Result<u8, Error> {
    let export = export::running().map_err(unusable)?;
    let init = guest_init(export.as_ref())?;
    check_host()?;
    let kernel = guest_kernel(export.as_ref())?;

    let files = [Entry::Symlink {
        path: "usr/bin/ap",
        target: INIT_PATH,
    }];
    let deadline = Deadline::after(timeout);
    let guest = Guest {
        kernel: kernel.into(),
        init,
        files: &files,
        layers: devices.layers,
        request,
        deadline: deadline.clone(),
        confine: true,
        input,
    };
    let mut relay = Relay::start(deadline, output);
    // A run reads nothing of the screen once it ends.
    let mut screen = None;
    let desktop = (devices.desktop).map(|desktop| (&mut screen, desktop.shared));
    let result = boot_machine(
        guest,
        devices.shares,
        devices.link,
        desktop,
        devices.calls,
        |from_guest| match from_guest {
            FromGuest::Report(report) => relay.send(match report {
                Report::Ready(release) => Piece::Release(release.to_owned()),
                Report::Stdout(bytes) => Piece::Stdout(bytes.to_vec()),
                Report::Stderr(bytes) => Piece::Stderr(bytes.to_vec()),
                Report::Exec(id, message) => Piece::Exec(id, message.clone()),
                Report::ExecTook(id) => Piece::ExecTook(id),
                Report::Open(url) => Piece::Open(url.to_vec()),
                Report::Call(id, call) => Piece::Call(id, call.clone()),
            }),
            FromGuest::Acp(message) => relay.send(Piece::Acp(message.to_vec())),
            FromGuest::LeftOut => relay.send(Piece::LeftOut),
            FromGuest::Model(model) => relay.send(Piece::Model(model.to_vec())),
        },
    );
    off();
    relay.finish();
    result.map(|status| status.unwrap_or(0))
}

enum Piece {
    Release(String),
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exec(u32, ToHost),
    ExecTook(u32),
    Open(Vec<u8>),
    Call(u32, Option<Call>),
    Acp(Vec<u8>),
    LeftOut,
    Model(Vec<u8>),
}

/// What of its harness's turns a guest sends the host.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turns {
    Nothing,
    /// Those that it reads in the file that the harness keeps its session in.
    File,
    /// The ACP messages of a session, and its model.
    Session,
}

/// What of its harness's turns a guest that gets `request` sends.
fn turns(request: Option<&ToGuest>) -> Turns {
    match request {
        Some(ToGuest::Session(..)) => Turns::Session,
        Some(ToGuest::Start(start)) if start.session_files.is_some() || start.replay.is_some() => {
            Turns::File
        }
        _ => Turns::Nothing,
    }
}

/// Hands output to a thread of its own, so that a reader that doesn't read
/// can't hold the VM past its deadline. Each piece is acknowledged once
/// written, and no wait goes past the deadline.
struct Relay {
    pieces: Sender<Piece>,
    written: Receiver<()>,
    unwritten: usize,
    deadline: Deadline,
}

impl Relay {
    /// A relay whose waits end at `deadline`.
    fn start(deadline: Deadline, output: impl FnMut(FromGuest) + Send + 'static) -> Self {
        let (pieces, received) = mpsc::channel();
        let (acknowledge, written) = mpsc::channel();
        thread::spawn(move || forward(&received, &acknowledge, output));
        Relay {
            pieces,
            written,
            unwritten: 0,
            deadline,
        }
    }

    /// Sends a piece, waiting for room first. Past the deadline the piece is
    /// dropped, because the machine is about to be stopped.
    fn send(&mut self, piece: Piece) {
        while self.unwritten >= OUTPUT_WINDOW {
            if !self.wait() {
                return;
            }
        }
        self.unwritten += 1;
        let _ = self.pieces.send(piece);
    }

    /// Waits for everything sent to be written, up to the deadline.
    fn finish(&mut self) {
        while self.unwritten > 0 && self.wait() {}
    }

    fn wait(&mut self) -> bool {
        loop {
            let wait = self.deadline.wait();
            if wait.is_zero() {
                return false;
            }
            match self.written.recv_timeout(wait) {
                Ok(()) => {
                    self.unwritten -= 1;
                    return true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

fn forward(pieces: &Receiver<Piece>, written: &Sender<()>, mut output: impl FnMut(FromGuest)) {
    for piece in pieces {
        output(match &piece {
            Piece::Release(release) => FromGuest::Report(Report::Ready(release)),
            Piece::Stdout(bytes) => FromGuest::Report(Report::Stdout(bytes)),
            Piece::Stderr(bytes) => FromGuest::Report(Report::Stderr(bytes)),
            Piece::Exec(id, message) => FromGuest::Report(Report::Exec(*id, message)),
            Piece::ExecTook(id) => FromGuest::Report(Report::ExecTook(*id)),
            Piece::Open(url) => FromGuest::Report(Report::Open(url)),
            Piece::Call(id, call) => FromGuest::Report(Report::Call(*id, call)),
            Piece::Acp(message) => FromGuest::Acp(message),
            Piece::LeftOut => FromGuest::LeftOut,
            Piece::Model(model) => FromGuest::Model(model),
        });
        if written.send(()).is_err() {
            return;
        }
    }
}

/// Boots `guest`, calls `on_report` with what its init reports, and returns
/// once the machine has powered off, with the status of the guest's command
/// if it had one. `on_report` runs on the vCPU thread, so it must not block
/// past the timeout, or the timeout can't stop the guest.
///
/// The VM lives inside this call, on this thread. When it returns, for any
/// reason, the VM is gone.
pub fn boot(guest: Guest, on_report: impl FnMut(Report)) -> Result<Option<u8>, Error> {
    boot_sharing(guest, None, on_report)
}

/// Boots `guest` as [`boot`] does, handing on a harness's messages too, such
/// as [`FromGuest::Model`].
pub fn boot_session(guest: Guest, on_report: impl FnMut(FromGuest)) -> Result<Option<u8>, Error> {
    boot_machine(guest, None, None, None, false, on_report)
}

/// What a machine that runs no harness hands on, which is only reports, as
/// `on_report` takes them.
fn reports<'a>(mut on_report: impl FnMut(Report) + 'a) -> impl FnMut(FromGuest) + 'a {
    move |from_guest| {
        if let FromGuest::Report(report) = from_guest {
            on_report(report);
        }
    }
}

/// Boots `guest` as [`boot`] does, with `shares`, if it has any.
pub fn boot_sharing(
    guest: Guest,
    shares: Option<Shares>,
    on_report: impl FnMut(Report),
) -> Result<Option<u8>, Error> {
    boot_linked(guest, shares, None, on_report)
}

/// Boots `guest` as [`boot_sharing`] does, with a network device if it has a
/// `link`: a socket that keeps message boundaries, which gets each of the
/// guest's Ethernet frames as a message, and whose messages reach the guest
/// as frames. Nothing else gets the guest's frames.
pub fn boot_linked(
    guest: Guest,
    shares: Option<Shares>,
    link: Option<OwnedFd>,
    on_report: impl FnMut(Report),
) -> Result<Option<u8>, Error> {
    boot_machine(guest, shares, link, None, false, reports(on_report))
}

/// Boots `guest` as [`boot`] does, with a desktop: a display device, a
/// keyboard, a pointer, memory past what it boots with that the init can add,
/// and the init is told that its compositor is at [`COMPOSITOR`].
/// [`Input::send_events`] reaches the keyboard and the pointer. The display
/// shares its screen through `shared`, if there is one, which a window shows.
/// Once the machine ends, `screen` holds the VMM's copy of the guest's
/// screen, as [`Gpu::screen`] gives it, or `None` if the guest never flushed
/// it, and `shared` is closed, which closes the window.
pub fn boot_desktop(
    guest: Guest,
    shared: Option<Shared>,
    screen: &mut Option<Vec<u8>>,
    on_report: impl FnMut(Report),
) -> Result<Option<u8>, Error> {
    boot_machine(
        guest,
        None,
        None,
        Some((screen, shared)),
        false,
        reports(on_report),
    )
}

/// The disk at [`INIT_DEVICE`], which holds `init` and `files`.
pub fn init_disk(init: Box<dyn Disk>, files: &[Entry]) -> io::Result<Block> {
    Block::new(InitDisk::new(init, files)?, b"init", INIT_READ_AHEAD)
}

/// Boots `guest` with `shares`, a network device on `link`, and a desktop
/// if it has one, whose init is told that the agent may call an agent if
/// `calls`, and hands what the guest sends to `on_report`.
fn boot_machine(
    guest: Guest,
    shares: Option<Shares>,
    link: Option<OwnedFd>,
    desktop: Option<(&mut Option<Vec<u8>>, Option<Shared>)>,
    calls: bool,
    on_report: impl FnMut(FromGuest),
) -> Result<Option<u8>, Error> {
    let (screen, shared) = match desktop {
        Some((screen, shared)) => (Some(screen), shared),
        None => (None, None),
    };
    let (sockets, serving) =
        shares.map_or_else(Default::default, |shares| (shares.sockets, shares.serving));
    if serving.iter().any(|server| *server >= sockets.len()) {
        return Err(Error::Failed("a share has no share server".to_owned()));
    }
    let share_count = serving.len();
    let (arguments, devices) = kernel_arguments(
        &guest.layers,
        share_count,
        link.is_some(),
        screen.is_some(),
        calls,
    )?;
    let run_frame = guest.request.as_ref().map(request_frame).transpose()?;
    let wants_status = run_frame.is_some();
    let turns = turns(guest.request.as_ref());
    let init = init_disk(guest.init, guest.files)
        .map_err(|error| failed("can't make the init's disk", error))?;

    let vm_failed = |error: io::Error| failed("can't start the VM", error);
    let memory = GuestMemory::growable(MEMORY, mapped_memory(screen.is_some()));
    let vm = Vm::new(memory.map_err(vm_failed)?).map_err(vm_failed)?;
    vm.add_interrupt_controllers().map_err(vm_failed)?;
    let bad_kernel = |error: loader::Error| Error::Failed(format!("bad kernel: {error:?}"));
    let entry =
        loader::load(vm.memory(), &guest.kernel, &arguments, &devices).map_err(bad_kernel)?;
    // The guest has its own copy now, and a run lasts long.
    drop(guest.kernel);
    let mut vcpu = vm.create_vcpu().map_err(vm_failed)?;
    vm.expose_cpu_features(&vcpu).map_err(vm_failed)?;
    loader::enter(&vcpu, &entry).map_err(vm_failed)?;

    let disks = guest
        .layers
        .into_iter()
        .map(|layer| {
            let name = root::name(&layer.digest).as_bytes().to_vec();
            Block::new(layer.disk, &name, LAYER_READ_AHEAD)
                .map_err(|error| failed("can't read a layer", error))
        })
        .collect::<Result<_, Error>>()?;
    let net = link
        .map(|link| Net::new(link, net::MAC))
        .transpose()
        .map_err(|error| failed("can't attach the network", error))?;
    let relays = (sockets.into_iter())
        .map(|socket| ShareRelay::new(socket, guest.deadline.clone()))
        .collect::<io::Result<_>>()
        .map_err(|error| failed("can't reach the share server", error))?;
    let parts = Parts {
        init,
        disks,
        shares: serving,
        net,
        display: screen
            .is_some()
            .then(|| shared.map_or_else(Gpu::new, Gpu::sharing)),
        inputs: match screen.is_some() {
            true => vec![
                InputDevice::new(Kind::Keyboard),
                InputDevice::new(Kind::Pointer),
            ],
            false => Vec::new(),
        },
        mem: (USES_VIRTIO_MEM && screen.is_some())
            .then(|| Mem::new(MEMORY as u64, (DESKTOP_MEMORY - MEMORY) as u64)),
        relays,
    };
    let lines = |line| vm.interrupt(line);
    let waker = guest
        .input
        .map_or_else(Arc::default, |input| Arc::clone(&input.waker));
    // Only a run, or a machine with a desktop, takes requests that have a
    // time limit.
    let rings = guest.input.is_some() || parts.display.is_some();
    let alarm = Alarm::start(Arc::clone(&waker), rings);
    let mut machine = Machine::new(
        vm.memory(),
        lines,
        parts,
        (run_frame, turns),
        guest.input,
        on_report,
        Box::new(alarm),
    );
    if let Some((device, _)) = &machine.net {
        let receiver = device.receiver();
        let waker = Arc::clone(&waker);
        thread::spawn(move || receiver.run(|| waker.wake()));
    }
    if guest.confine {
        let input = guest.input.into_iter().flat_map(|input| input.sources);
        let share_servers = machine.relays.iter().map(ShareRelay::descriptor);
        let link = machine.net.as_ref().map(|(device, _)| device.descriptor());
        let disks = (machine.disks.iter())
            .chain([&machine.init])
            .filter_map(|(disk, _)| disk.descriptor());
        let readable: Vec<RawFd> = input
            .chain(share_servers)
            .chain(link)
            .chain(disks)
            .collect();
        confine(&readable).map_err(|error| failed("can't confine ap", error))?;
    }
    // The kernel's log goes nowhere yet.
    let mut serial = Serial::new();
    let stop = vcpu.run_waking(&guest.deadline, &mut serial, &mut machine, &waker);
    if let (Some(screen), Some((display, _))) = (screen, &machine.display) {
        *screen = display.screen().map(<[u8]>::to_vec);
    }
    machine.outcome(stop.map_err(vm_failed)?, wants_status)
}

/// Confines this process as [`vmm::confine::confine`] does. A panic after
/// that prints no backtrace, even when the user's environment asks Rust for
/// one, because a backtrace makes calls that the process may no longer make,
/// such as one that opens this program's file, and Linux kills it for them.
fn confine(readable: &[RawFd]) -> io::Result<()> {
    std::panic::set_hook(Box::new(|info| {
        let thread = thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let _ = writeln!(output::stderr(), "\nthread '{name}' {info}");
    }));
    vmm::confine::confine(readable)
}

/// The memory the VMM maps for a machine: what it boots with, or with a
/// desktop, what it can grow to.
fn mapped_memory(desktop: bool) -> usize {
    if desktop { DESKTOP_MEMORY } else { MEMORY }
}

/// What to tell the kernel: the order to stack the layers in, with a
/// desktop, how much memory the guest can grow to, and where its compositor
/// is, and if `calls`, that the agent may call an agent. Also the devices to
/// tell it of: the vsock device, each layer's disk, and then each of the
/// others.
fn kernel_arguments(
    layers: &[Layer],
    shares: usize,
    network: bool,
    desktop: bool,
    calls: bool,
) -> Result<(String, Vec<loader::Device>), Error> {
    // The network device takes a slot, and the desktop one for each of its
    // display, keyboard, pointer, and (on arm64) virtio-mem device.
    let others = usize::from(network) + DESKTOP_DEVICES * usize::from(desktop);
    let most = MAX_DEVICES - others;
    if layers.len() + shares > most {
        return Err(Error::Failed(format!(
            "a run can have at most {most} layers and shares for now, and this one has {}",
            layers.len() + shares
        )));
    }
    let mut arguments = ARGUMENTS.to_owned();
    let mut names = Vec::new();
    for layer in layers {
        let name = root::name(&layer.digest);
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(Error::Failed(format!(
                "a layer has a bad digest: {:?}",
                layer.digest
            )));
        }
        names.push(name);
    }
    let slots = (0..=(layers.len() + shares + others) as u32).map(|slot| loader::Device {
        address: DEVICE_ADDRESS + u64::from(slot) * DEVICE_SIZE,
        line: LINE + slot,
    });
    let devices = [INIT_DEVICE].into_iter().chain(slots).collect();
    if !names.is_empty() {
        arguments.push(' ');
        arguments.push_str(&root::parameter(&names));
    }
    if desktop {
        arguments.push(' ');
        arguments.push_str(&root::memory_parameter(DESKTOP_MEMORY));
        arguments.push(' ');
        arguments.push_str(&root::compositor_parameter(COMPOSITOR));
    }
    if calls {
        arguments.push(' ');
        arguments.push_str(&root::calls_parameter());
    }
    Ok((arguments, devices))
}

fn request_frame(request: &ToGuest) -> Result<Vec<u8>, Error> {
    let mut frame = Vec::new();
    request
        .write(&mut frame)
        .map_err(|error| Error::Failed(format!("can't send the command: {error:?}")))?;
    Ok(frame)
}

fn failed(context: &str, error: io::Error) -> Error {
    Error::Failed(format!("{context}: {error}"))
}

/// The vsock device, the init's disk, the layers' disks, the shares' devices,
/// the network device, the desktop's devices, and the host's end of the
/// channel. It all runs on the vCPU thread, during the guest's exits.
struct Machine<'vm, F, I> {
    vsock: Vsock,
    /// The disk that holds the init, and its interrupt.
    init: (Block, I),
    /// Each layer's disk, bottom first, and its interrupt.
    disks: Vec<(Block, I)>,
    /// Each share's device, in share order, its interrupt, and the index in
    /// `relays` of its server.
    shares: Vec<(Fs, I, usize)>,
    /// The network device and its interrupt, when the guest has a link.
    net: Option<(Net, I)>,
    /// The display device and its interrupt, when the guest has a screen.
    display: Option<(Gpu, I)>,
    /// The keyboard and the pointer, and their interrupts, when the guest
    /// has a desktop.
    inputs: Vec<(InputDevice, I)>,
    /// The virtio-mem device and its interrupt, on an arm64 desktop guest.
    mem: Option<(Mem, I)>,
    /// Each share server's socket.
    relays: Vec<ShareRelay>,
    memory: &'vm GuestMemory,
    interrupt: I,
    connection: Option<Connection>,
    frame: Vec<u8>,
    /// The request to send once the init is ready.
    run_frame: Option<Vec<u8>>,
    /// What of the harness's turns the guest sends on the init's connection.
    turns: Turns,
    finished: bool,
    ready: bool,
    status: Option<u8>,
    failure: Option<String>,
    on_report: F,
    input: Option<&'vm Input>,
    /// The connection the guest opened for the keys of a harness in a
    /// terminal.
    keys: Option<Connection>,
    /// Connections the guest opened for commands beside the harness, which
    /// no command has yet. The vsock device bounds them, because
    /// [`Machine::accept`] lets go of each that ended.
    spares: VecDeque<Connection>,
    /// Connections the init opened for the tools of apps on the host, which
    /// no tool has yet.
    tool_spares: VecDeque<Connection>,
    /// Each command's connection, and what it has sent of a frame so far.
    bound: BTreeMap<u32, (Connection, Vec<u8>)>,
    /// The connection that asks to open a URL, what it has sent of its frame
    /// so far, and the time the frame has to arrive whole by. There is one at
    /// a time.
    opening: Option<(Connection, Vec<u8>, Instant)>,
    /// The connection that asks for a computer-use tool, and how far the
    /// host has come with it. There is one at a time.
    computing: Option<(Connection, Computing)>,
    /// The connections that asked for a computer-use tool while another was
    /// carried out, the first first, each with the time its request has to
    /// arrive whole by. The vsock device bounds them as it does `spares`.
    waiting: VecDeque<(Connection, Instant)>,
    /// The connections that ask to call an agent, each with how far the
    /// host has come with it. The vsock device bounds them.
    calling: Vec<(Connection, Calling)>,
    /// The id of the last call of an agent reported.
    called: u32,
    /// What tells the time, and wakes the machine when a wait that
    /// [`Machine::next_limit`] gives has come to an end.
    clock: Box<dyn Clock + 'vm>,
}

/// The time, and an alarm, for a wait that ends on time though the guest does
/// nothing.
trait Clock {
    fn now(&self) -> Instant;
    /// Has [`Bus::woken`] run at `at`, or soon after, in place of any
    /// time set before, or at no time for `None`.
    fn wake_at(&self, at: Option<Instant>);
}

/// A [`Clock`] whose alarm a thread of its own rings, through a [`Waker`],
/// until it drops.
struct Alarm(Arc<Ringing>);

/// What the alarm's thread waits on: the time it rings at, and whether it
/// is gone.
#[derive(Default)]
struct Ringing {
    at: Mutex<(Option<Instant>, bool)>,
    set: Condvar,
}

impl Alarm {
    /// An alarm that rings through `waker`, with a thread only if `rings`.
    fn start(waker: Arc<Waker>, rings: bool) -> Self {
        let ringing = Arc::new(Ringing::default());
        if rings {
            let ringing = Arc::clone(&ringing);
            thread::spawn(move || ringing.ring(&waker));
        }
        Alarm(ringing)
    }
}

impl Ringing {
    /// Wakes `waker` each time a time set comes, until the alarm drops.
    fn ring(&self, waker: &Waker) {
        let mut at = self.at.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            at = match *at {
                (_, true) => return,
                (None, false) => self.set.wait(at).unwrap_or_else(PoisonError::into_inner),
                (Some(time), false) => match time.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => {
                        let waited = self.set.wait_timeout(at, left);
                        waited.unwrap_or_else(PoisonError::into_inner).0
                    }
                    _ => {
                        at.0 = None;
                        waker.wake();
                        at
                    }
                },
            };
        }
    }
}

impl Clock for Alarm {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wake_at(&self, time: Option<Instant>) {
        let mut at = self.0.at.lock().unwrap_or_else(PoisonError::into_inner);
        // Most calls change nothing, and shouldn't wake the alarm's thread.
        if at.0 != time {
            at.0 = time;
            self.0.set.notify_all();
        }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        let mut at = self.0.at.lock().unwrap_or_else(PoisonError::into_inner);
        at.1 = true;
        self.0.set.notify_all();
    }
}

/// How far the host has come with a computer-use request.
enum Computing {
    /// What the guest has sent of its frame so far, and the time the frame
    /// has to arrive whole by.
    Reading(Vec<u8>, Instant),
    /// The reports still to hand to the keyboard or the pointer, the first
    /// first, each a sequence of events that the device ends with a report.
    Pressing(VecDeque<(Kind, Vec<InputEvent>)>),
    /// The input is in its devices, and the answer waits for the screen to
    /// settle.
    Settling(Settling),
    /// The frames of the answer, how many of their bytes the guest has
    /// taken, and the time it has to take them all by.
    Answering(Vec<u8>, usize, Instant),
}

/// How far the host has come with a request to call an agent.
enum Calling {
    /// What the guest has sent of its frame so far.
    Reading(Vec<u8>),
    /// The call was reported with this id, and waits for its answer.
    Asked(u32),
    /// The frames of the answer, and how many of their bytes the guest has
    /// taken.
    Answering(Vec<u8>, usize),
}

/// What the guest reported about a command beside the harness, kept until the
/// lock on the commands is let go.
enum ExecReport {
    Message(u32, ToHost),
    Took(u32),
}

/// The devices a machine gets beside its vsock device, before each has an
/// interrupt line.
struct Parts {
    /// The disk that holds the init.
    init: Block,
    disks: Vec<Block>,
    /// For each share, the index in `relays` of the server that serves it.
    shares: Vec<usize>,
    net: Option<Net>,
    display: Option<Gpu>,
    inputs: Vec<InputDevice>,
    mem: Option<Mem>,
    relays: Vec<ShareRelay>,
}

/// An interrupt line that a device raises.
trait Line {
    fn pulse(&self);
}

impl Line for Interrupt<'_> {
    fn pulse(&self) {
        // A failed pulse leaves the guest waiting, and the timeout ends it.
        let _ = Interrupt::pulse(self);
    }
}

impl<'vm, F: FnMut(FromGuest), I: Line> Machine<'vm, F, I> {
    /// A machine whose devices take the lines that `line` gives, in the order
    /// of their slots: the vsock device's first, then each disk's, each
    /// share's, the network device's, the display device's, and each input
    /// device's. It sends `run_frame` once the init is ready, which starts
    /// a session if `session` says so, and tells the time by `clock`.
    fn new(
        memory: &'vm GuestMemory,
        line: impl Fn(u32) -> I,
        parts: Parts,
        (run_frame, turns): (Option<Vec<u8>>, Turns),
        input: Option<&'vm Input>,
        on_report: F,
        clock: Box<dyn Clock + 'vm>,
    ) -> Self {
        let mut lines = (LINE + 1..).map(&line);
        let disks = parts.disks.into_iter().zip(&mut lines).collect();
        let serving = &parts.shares;
        let shares = (serving.iter().enumerate())
            .zip(&mut lines)
            .map(|((index, server), line)| {
                let before = serving[..index].iter().filter(|other| *other == server);
                let device = Fs::new(before.count() as u32, share::tag(index).as_bytes());
                (device, line, *server)
            })
            .collect();
        // Only a device that is there takes a line.
        let net = (parts.net).and_then(|net| Some((net, lines.next()?)));
        let display = (parts.display).and_then(|display| Some((display, lines.next()?)));
        let inputs = parts.inputs.into_iter().zip(&mut lines).collect();
        let mem = (parts.mem).and_then(|mem| Some((mem, lines.next()?)));
        // Only a run has keys for its harness, commands beside it, URLs to
        // open, and agents to call. A run, or a machine with a desktop,
        // answers computer-use requests. A machine with a virtio-mem device
        // grows it when the guest connects to `MEMORY_PORT`.
        let mut ports = vec![PORT];
        if input.is_some() {
            ports.extend([
                EXEC_PORT,
                KEYS_PORT,
                OPEN_PORT,
                COMPUTER_PORT,
                CALL_PORT,
                TOOL_PORT,
            ]);
        } else if display.is_some() {
            ports.push(COMPUTER_PORT);
        }
        if mem.is_some() {
            ports.push(MEMORY_PORT);
        }
        Machine {
            vsock: Vsock::new(GUEST_CID, &ports),
            init: (parts.init, line(INIT_DEVICE.line)),
            disks,
            shares,
            net,
            display,
            inputs,
            mem,
            relays: parts.relays,
            memory,
            interrupt: line(LINE),
            connection: None,
            frame: Vec::new(),
            run_frame,
            turns,
            finished: false,
            ready: false,
            status: None,
            failure: None,
            on_report,
            input,
            keys: None,
            spares: VecDeque::new(),
            tool_spares: VecDeque::new(),
            bound: BTreeMap::new(),
            opening: None,
            computing: None,
            waiting: VecDeque::new(),
            calling: Vec::new(),
            called: 0,
            clock,
        }
    }

    /// How the machine ended, once it stopped this way: the status of the
    /// guest's command, if `wants_status`, or why it failed.
    fn outcome(self, stop: Stop, wants_status: bool) -> Result<Option<u8>, Error> {
        match (stop, self.failure, self.ready) {
            (Stop::TimedOut, ..) => Err(Error::TimedOut),
            (_, Some(reason), _) => Err(Error::Failed(reason)),
            (Stop::Shutdown, None, true) if wants_status && self.status.is_none() => Err(
                Error::Failed("the guest powered off before its command finished".to_owned()),
            ),
            (Stop::Shutdown, None, true) => Ok(self.status),
            (Stop::Shutdown, None, false) => Err(Error::Failed(
                "the guest powered off before its init reported ready".to_owned(),
            )),
            (stop, None, _) => Err(Error::Failed(format!(
                "the guest stopped unexpectedly: {stop:?}"
            ))),
        }
    }

    /// Takes what the guest has sent. Hanging up powers it off.
    fn run_host(&mut self) {
        self.accept();
        let Some(connection) = self.connection else {
            return;
        };
        let mut buffer = [0; 4096];
        while !self.finished {
            let len = self.vsock.recv(connection, &mut buffer);
            if len == 0 {
                return;
            }
            self.frame.extend_from_slice(&buffer[..len]);
            while !self.finished && frame_is_complete(&self.frame, self.turns != Turns::Nothing) {
                self.handle_frame(connection);
            }
        }
    }

    /// Takes the connections the guest has opened: the first to [`PORT`] is
    /// the init's, the first to [`KEYS_PORT`] takes the harness's keys, each
    /// to [`EXEC_PORT`] waits for a command, one to [`OPEN_PORT`] asks to
    /// open a URL, unless another still does, each to [`COMPUTER_PORT`]
    /// asks for a computer-use tool, in its turn, each to [`CALL_PORT`]
    /// asks to call an agent, each to [`TOOL_PORT`] waits for the tool of an
    /// app on the host, and each to [`MEMORY_PORT`] asks the virtio-mem
    /// device to grow. The agent can connect to any of these, but an app
    /// must hear from the init alone, so one to [`TOOL_PORT`] has to come
    /// from a port that only the init can take. First it lets go of those
    /// that ended while they waited for a command, for a tool, or for their
    /// turn, as all do when the guest resets the device, which then takes as
    /// many again.
    fn accept(&mut self) {
        let vsock = &mut self.vsock;
        let mut is_open = |connection: Connection| {
            let ended = vsock.guest_finished(connection);
            if ended {
                vsock.reset(connection);
            }
            !ended
        };
        self.spares.retain(|connection| is_open(*connection));
        self.tool_spares.retain(|connection| is_open(*connection));
        self.waiting.retain(|(connection, _)| is_open(*connection));
        while let Some(connection) = self.vsock.accept() {
            match connection.port() {
                EXEC_PORT => self.spares.push_back(connection),
                TOOL_PORT if is_reserved(connection.guest_port()) => {
                    self.tool_spares.push_back(connection);
                }
                TOOL_PORT => self.vsock.reset(connection),
                KEYS_PORT if self.keys.is_none() => self.keys = Some(connection),
                KEYS_PORT => self.vsock.close(connection),
                OPEN_PORT if self.opening.is_none() => {
                    let by = self.clock.now() + ARRIVAL;
                    self.opening = Some((connection, Vec::new(), by));
                }
                OPEN_PORT => self.vsock.reset(connection),
                COMPUTER_PORT => {
                    let by = self.clock.now() + ARRIVAL;
                    self.waiting.push_back((connection, by));
                }
                CALL_PORT => self
                    .calling
                    .push((connection, Calling::Reading(Vec::new()))),
                MEMORY_PORT => {
                    if !self.finished
                        && let Some((mem, interrupt)) = &mut self.mem
                        && mem.grow()
                    {
                        interrupt.pulse();
                    }
                    self.vsock.close(connection);
                }
                _ if self.connection.is_none() => self.connection = Some(connection),
                _ => self.vsock.close(connection),
            }
        }
    }

    /// Gives each new command beside the harness a connection, passes on
    /// what was sent to each, and reports what each has done, as far as its
    /// window allows. The connection of a command that ended is closed once
    /// `ap run` has written all its output, because the guest holds the
    /// harness's status until a forwarded connection's is. The connection of
    /// a command whose `ap exec` is gone is reset, because a close would wait
    /// for the command to read its input.
    fn serve_execs(&mut self) {
        let Some(input) = self.input else {
            return;
        };
        let mut reports = Vec::new();
        let mut execs = input.execs();
        let Machine {
            vsock,
            spares,
            tool_spares,
            bound,
            ..
        } = self;
        let mut ended = Vec::new();
        for (id, exec) in execs.iter_mut() {
            if exec.hung_up {
                ended.push((*id, true));
                continue;
            }
            if !bound.contains_key(id) {
                let spare = match exec.tool {
                    true => tool_spares.pop_front(),
                    false => spares.pop_front(),
                };
                let Some(spare) = spare else {
                    continue;
                };
                bound.insert(*id, (spare, Vec::new()));
            }
            let Some((connection, frame)) = bound.get_mut(id) else {
                continue;
            };
            while let Some(front) = exec.frames.front_mut() {
                let taken = vsock.send(*connection, front);
                front.drain(..taken);
                if !front.is_empty() {
                    break;
                }
                exec.frames.pop_front();
                reports.push(ExecReport::Took(*id));
            }
            if !exec.ended
                && let Some(end) = receive_exec(vsock, *connection, frame, exec, *id, &mut reports)
            {
                reports.push(ExecReport::Message(*id, end));
                exec.ended = true;
                exec.frames.clear();
            }
            if exec.ended && exec.unread == 0 {
                ended.push((*id, false));
            }
        }
        for (id, hung_up) in ended {
            execs.remove(&id);
            match bound.remove(&id) {
                Some((connection, _)) if hung_up => vsock.reset(connection),
                Some((connection, _)) => vsock.close(connection),
                None => {}
            }
        }
        drop(execs);
        for report in reports {
            match &report {
                ExecReport::Message(id, message) => self.report(Report::Exec(*id, message)),
                ExecReport::Took(id) => self.report(Report::ExecTook(*id)),
            }
        }
    }

    /// Reads the request to open a URL, once it has all come, and reports it.
    /// The connection is closed then, so the guest knows it was taken, and
    /// one that sends anything else, or ends first, or hasn't arrived whole
    /// by its time, or comes while the harness isn't running, is reset.
    fn serve_open(&mut self) {
        let Some((connection, mut frame, by)) = self.opening.take() else {
            return;
        };
        if !self.ready || self.run_frame.is_some() || self.finished {
            self.vsock.reset(connection);
            return;
        }
        if !read_frame(&mut self.vsock, connection, &mut frame) {
            match self.vsock.guest_finished(connection) || self.clock.now() >= by {
                true => self.vsock.reset(connection),
                false => self.opening = Some((connection, frame, by)),
            }
            return;
        }
        match ToHost::read(&mut frame.as_slice()) {
            Ok(Some(ToHost::Open(url))) => {
                self.vsock.close(connection);
                self.report(Report::Open(&url));
            }
            _ => self.vsock.reset(connection),
        }
    }

    /// Serves the guest's requests, as far as they can go now, and sets the
    /// alarm for the next one that has to end by a time.
    fn serve_requests(&mut self) {
        self.serve_open();
        self.serve_computer();
        self.serve_calls();
        self.clock.wake_at(self.next_limit());
    }

    /// When the first wait ends that ends though the guest does nothing: for
    /// the request to open a URL or the computer-use request to arrive whole,
    /// for the screen to settle, or for a computer-use answer to be read.
    fn next_limit(&self) -> Option<Instant> {
        let opening = self.opening.as_ref().map(|(_, _, by)| *by);
        let computing = (self.computing.as_ref()).and_then(|(_, computing)| match computing {
            Computing::Reading(_, by) | Computing::Answering(_, _, by) => Some(*by),
            Computing::Pressing(_) => None,
            Computing::Settling(settling) => {
                let now = self.clock.now();
                match settling.at(now) {
                    Settle::Until(at) => Some(at),
                    // It settled since it was last served.
                    Settle::Settled | Settle::Unsettled => Some(now),
                }
            }
        });
        opening.into_iter().chain(computing).min()
    }

    /// Carries out the computer-use requests, one at a time in the order
    /// they came, as far as they can go now.
    fn serve_computer(&mut self) {
        loop {
            if self.computing.is_none()
                && let Some((next, by)) = self.waiting.pop_front()
            {
                self.computing = Some((next, Computing::Reading(Vec::new(), by)));
            }
            let Some((connection, computing)) = self.computing.take() else {
                return;
            };
            if !self.serve_request(connection, computing) {
                return;
            }
        }
    }

    /// Carries out one computer-use request, as far as it can go now: reads
    /// it once it has all come, hands its reports to the keyboard or the
    /// pointer as they have room, waits for the screen to settle, and sends
    /// the answer, then closes the connection. One that ends before its
    /// answer is sent, that hasn't arrived whole by its time, whose answer the
    /// guest hasn't taken by its time, or that comes before the init's request
    /// is sent or after the machine is finished, is reset. Returns whether the
    /// request is over, and otherwise keeps it in `computing`.
    fn serve_request(&mut self, connection: Connection, mut computing: Computing) -> bool {
        if !self.ready || self.run_frame.is_some() || self.finished {
            self.vsock.reset(connection);
            return true;
        }
        loop {
            computing = match computing {
                Computing::Reading(mut frame, by) => {
                    let mut buffer = [0; 4096];
                    let len = self.vsock.recv(connection, &mut buffer);
                    frame.extend_from_slice(&buffer[..len]);
                    match frame_is_complete(&frame, false) {
                        true => self.carry_out(&frame),
                        false if len > 0 => Computing::Reading(frame, by),
                        false
                            if self.vsock.guest_finished(connection) || self.clock.now() >= by =>
                        {
                            self.vsock.reset(connection);
                            return true;
                        }
                        false => {
                            self.computing = Some((connection, Computing::Reading(frame, by)));
                            return false;
                        }
                    }
                }
                Computing::Pressing(mut reports) => {
                    self.press(&mut reports);
                    if !reports.is_empty() {
                        self.computing = Some((connection, Computing::Pressing(reports)));
                        return false;
                    }
                    Computing::Settling(Settling::after(self.clock.now()))
                }
                Computing::Settling(settling) => match settling.at(self.clock.now()) {
                    Settle::Settled => self.answer(&[ToGuest::Done]),
                    Settle::Unsettled => self.answer(&[ToGuest::Unsettled]),
                    Settle::Until(_) => {
                        self.computing = Some((connection, Computing::Settling(settling)));
                        return false;
                    }
                },
                Computing::Answering(frames, sent, by) => {
                    let Some(sent) = send_answer(&mut self.vsock, connection, &frames, sent) else {
                        return true;
                    };
                    if self.clock.now() >= by {
                        self.vsock.reset(connection);
                        return true;
                    }
                    self.computing = Some((connection, Computing::Answering(frames, sent, by)));
                    return false;
                }
            };
        }
    }

    /// What the host does with a computer-use request: refuses it, with the
    /// reason, unless it is well formed, and the machine has a desktop.
    fn carry_out(&self, frame: &[u8]) -> Computing {
        let request = match ToHost::read(&mut &frame[..]) {
            Ok(Some(ToHost::Computer(request))) => request,
            _ => return self.refused(MALFORMED),
        };
        let Some((display, _)) = &self.display else {
            return self.refused("this machine has no desktop");
        };
        match request {
            Computer::Screenshot => {
                let png = display.screenshot();
                let parts = png
                    .chunks(MAX_OUTPUT)
                    .map(|part| ToGuest::Png(part.to_vec()));
                self.answer(&parts.chain([ToGuest::Done]).collect::<Vec<_>>())
            }
            // Caps Lock would change the case of the letters that the host
            // types, and the compositor types them with it off.
            Computer::Type(_) if self.inputs.iter().any(|(device, _)| device.caps_lock()) => {
                self.answer(&[ToGuest::NoKey])
            }
            request => {
                let layout = self.input.map_or_else(Arc::default, Input::layout);
                match computer_reports(&request, &layout) {
                    Ok(reports) => Computing::Pressing(reports.into()),
                    Err(Unfit::Refused(reason)) => self.refused(&reason),
                    Err(Unfit::NoKey) => self.answer(&[ToGuest::NoKey]),
                }
            }
        }
    }

    /// An answer of these frames.
    fn answer(&self, messages: &[ToGuest]) -> Computing {
        Computing::Answering(frames(messages), 0, self.clock.now() + DELIVERY)
    }

    fn refused(&self, reason: &str) -> Computing {
        self.answer(&[ToGuest::Refused(reason.as_bytes().to_vec())])
    }

    /// Passes on each request to call an agent, as far as it can go now:
    /// reads it once it has all come, reports it with an id of its own,
    /// and sends the answer that [`Input::answer_call`] gives that id, then
    /// closes the connection. A malformed request is refused. One that ends
    /// before its answer is sent is reported again, as given up on, and
    /// reset, and its answer is dropped. One that comes before the init's
    /// request is sent, or after the machine is finished, is reset. Each
    /// goes on beside the others.
    fn serve_calls(&mut self) {
        // Only a run takes calls, and an answer comes only once its call
        // was reported, so one for no connection here has nowhere to go.
        let Some(input) = self.input else {
            return;
        };
        let mut answers = input.answers();
        for (connection, mut calling) in mem::take(&mut self.calling) {
            if !self.ready || self.run_frame.is_some() || self.finished {
                self.vsock.reset(connection);
                continue;
            }
            if let Calling::Reading(frame) = &mut calling {
                if read_frame(&mut self.vsock, connection, frame) {
                    calling = match ToHost::read(&mut &frame[..]) {
                        Ok(Some(ToHost::Call(call))) => {
                            self.called = self.called.wrapping_add(1);
                            self.report(Report::Call(self.called, &Some(call)));
                            Calling::Asked(self.called)
                        }
                        _ => Calling::Answering(frames(&[ToGuest::Refused(MALFORMED.into())]), 0),
                    };
                } else if self.vsock.guest_finished(connection) {
                    self.vsock.reset(connection);
                    continue;
                }
            }
            if let Calling::Asked(id) = calling {
                if self.vsock.guest_finished(connection) {
                    self.report(Report::Call(id, &None));
                    self.vsock.reset(connection);
                    continue;
                }
                if let Some(frames) = answers.remove(&id) {
                    calling = Calling::Answering(frames, 0);
                }
            }
            if let Calling::Answering(frames, sent) = &mut calling {
                match send_answer(&mut self.vsock, connection, frames, *sent) {
                    Some(taken) => *sent = taken,
                    None => continue,
                }
            }
            self.calling.push((connection, calling));
        }
    }

    /// Hands `reports` to their devices, the first first, while each has
    /// room for the next.
    fn press(&mut self, reports: &mut VecDeque<(Kind, Vec<InputEvent>)>) {
        while let Some((kind, events)) = reports.front() {
            let device = self
                .inputs
                .iter_mut()
                .find(|(device, _)| device.kind() == *kind);
            let Some((device, interrupt)) = device else {
                // A machine with a desktop has both devices.
                reports.clear();
                return;
            };
            match device.send(self.memory, events) {
                Ok(true) => interrupt.pulse(),
                Ok(false) => {}
                Err(_) => return,
            }
            reports.pop_front();
        }
    }

    /// Hands queued input to the vsock device, once the harness has been
    /// asked to start, as much as fits: a stop on the init's connection, and
    /// keys on their own.
    fn pass_input(&mut self) {
        let Some(input) = self.input else {
            return;
        };
        if !self.ready || self.run_frame.is_some() || self.finished {
            return;
        }
        for (queue, connection) in [(&input.stops, self.connection), (&input.keys, self.keys)] {
            let Some(connection) = connection else {
                continue;
            };
            let mut queued = lock(queue);
            if !queued.is_empty() {
                let taken = self.vsock.send(connection, &queued);
                queued.drain(..taken);
            }
        }
        input.room.notify_all();
    }

    /// Hands each sequence of events the host sent to its device, as far as
    /// the device has room. The rest wait for the guest to take some. It
    /// follows each [`Machine::pass_input`], before the vsock device sends
    /// what that handed it, so that the key of a lock reaches the guest ahead
    /// of the locks it leaves, which it would undo.
    fn pass_events(&mut self) {
        let Some(input) = self.input else {
            return;
        };
        let mut waiting = input.events.lock().unwrap_or_else(PoisonError::into_inner);
        let mut full = Vec::new();
        waiting.0.retain(|(kind, events)| {
            let device = self
                .inputs
                .iter_mut()
                .find(|(device, _)| device.kind() == *kind);
            let Some((device, interrupt)) = device else {
                return false;
            };
            // A shorter sequence might fit, but would overtake.
            if full.contains(kind) {
                return true;
            }
            match device.send(self.memory, events) {
                Ok(got) => {
                    if got {
                        interrupt.pulse();
                    }
                    false
                }
                Err(Full) => {
                    full.push(*kind);
                    true
                }
            }
        });
    }

    fn handle_frame(&mut self, connection: Connection) {
        let mut rest = self.frame.as_slice();
        let message = ToHost::read(&mut rest);
        let used = self.frame.len() - rest.len();
        let running = self.ready && self.run_frame.is_none();
        match message {
            Ok(Some(ToHost::AskTime)) if !self.ready => self.tell_time(connection),
            Ok(Some(ToHost::Ready(release))) if !self.ready => {
                self.handle_ready(connection, &release)
            }
            Ok(Some(ToHost::Stdout(bytes))) if running => self.report(Report::Stdout(&bytes)),
            Ok(Some(ToHost::Stderr(bytes))) if running => self.report(Report::Stderr(&bytes)),
            Ok(Some(ToHost::Acp(message))) if running && self.turns != Turns::Nothing => {
                (self.on_report)(FromGuest::Acp(&message));
            }
            Ok(Some(ToHost::LeftOut)) if running && self.turns == Turns::File => {
                (self.on_report)(FromGuest::LeftOut);
            }
            Ok(Some(ToHost::Model(model))) if running && self.turns == Turns::Session => {
                (self.on_report)(FromGuest::Model(&model));
            }
            Ok(Some(ToHost::Exited(status))) if running => {
                self.status = Some(status);
                self.hang_up(connection);
            }
            Ok(Some(ToHost::Failed(reason))) if running => {
                let reason = String::from_utf8_lossy(&reason);
                self.give_up(connection, agentfile::printable(&reason));
            }
            _ => self.give_up(
                connection,
                "the guest's init didn't report ready".to_owned(),
            ),
        }
        self.frame.drain(..used);
    }

    fn tell_time(&mut self, connection: Connection) {
        let time = SystemTime::now().duration_since(UNIX_EPOCH);
        let frame = request_frame(&ToGuest::Time(time.unwrap_or_default()));
        if !frame.is_ok_and(|frame| self.vsock.send(connection, &frame) == frame.len()) {
            self.give_up(connection, "can't send the time to the guest".to_owned());
        }
    }

    fn handle_ready(&mut self, connection: Connection, release: &[u8]) {
        let Some(release) = printable(release) else {
            self.give_up(
                connection,
                "the guest reported an invalid release".to_owned(),
            );
            return;
        };
        self.ready = true;
        self.report(Report::Ready(&release));
        match self.run_frame.take() {
            Some(frame) if self.vsock.send(connection, &frame) == frame.len() => {}
            Some(_) => self.give_up(connection, "can't send the command to the guest".to_owned()),
            None => self.hang_up(connection),
        }
    }

    fn report(&mut self, report: Report) {
        (self.on_report)(FromGuest::Report(report));
    }

    fn give_up(&mut self, connection: Connection, reason: String) {
        self.failure = Some(reason);
        self.hang_up(connection);
    }

    fn hang_up(&mut self, connection: Connection) {
        self.finished = true;
        self.vsock.close(connection);
    }
}

/// Reads what the command on `connection` has sent, while its window has
/// room, into `reports`. Returns how it ended, if it has: its status, or why
/// the host gave up on it.
fn receive_exec(
    vsock: &mut Vsock,
    connection: Connection,
    frame: &mut Vec<u8>,
    exec: &mut Exec,
    id: u32,
    reports: &mut Vec<ExecReport>,
) -> Option<ToHost> {
    let mut buffer = [0; 4096];
    while exec.unread < EXEC_WINDOW {
        if !frame_is_complete(frame, false) {
            let len = vsock.recv(connection, &mut buffer);
            if len == 0 {
                return vsock.guest_finished(connection).then(|| {
                    ToHost::Failed(b"the guest closed the command's connection".to_vec())
                });
            }
            frame.extend_from_slice(&buffer[..len]);
            continue;
        }
        let mut rest = frame.as_slice();
        let message = ToHost::read(&mut rest);
        let used = frame.len() - rest.len();
        frame.drain(..used);
        match message {
            Ok(Some(output @ (ToHost::Stdout(_) | ToHost::Stderr(_)))) => {
                exec.unread += 1;
                reports.push(ExecReport::Message(id, output));
            }
            Ok(Some(end @ (ToHost::Exited(_) | ToHost::Failed(_)))) => return Some(end),
            _ => {
                return Some(ToHost::Failed(
                    b"the guest sent a malformed message for the command".to_vec(),
                ));
            }
        }
    }
    None
}

/// Whether `bytes` hold a whole frame, or a length that can't be one. The
/// guest chooses the length, so nothing waits for more than a frame can
/// hold: [`MAX_BODY`], or where one of the harness's ACP messages can come,
/// as `acp` says, a tag and one, so that one comes whole. [`ToHost::read`]
/// refuses a frame that is longer than its tag allows.
fn frame_is_complete(bytes: &[u8], acp: bool) -> bool {
    let Some(header) = bytes.first_chunk::<HEADER_SIZE>() else {
        return false;
    };
    let length = u32::from_le_bytes(*header) as usize;
    let most = match acp {
        true => 1 + MAX_ACP,
        false => MAX_BODY,
    };
    length > most || bytes.len() >= HEADER_SIZE + length
}

/// Why the host refuses a request that isn't the one its port takes.
const MALFORMED: &str = "the request is malformed";

/// Reads what has come of the frame on `connection` into `frame`, until the
/// frame is whole or nothing more has come. Returns whether it is whole.
fn read_frame(vsock: &mut Vsock, connection: Connection, frame: &mut Vec<u8>) -> bool {
    let mut buffer = [0; 4096];
    while !frame_is_complete(frame, false) {
        let len = vsock.recv(connection, &mut buffer);
        if len == 0 {
            return false;
        }
        frame.extend_from_slice(&buffer[..len]);
    }
    true
}

/// Sends the guest what it hasn't taken of the answer `frames` on
/// `connection`, past the `sent` bytes it has, as far as it takes it now,
/// and closes the connection once it has all of it. A connection that the
/// guest finished before it took all of it is reset. Returns how many bytes
/// the guest has taken, or `None` once the connection is closed or reset.
fn send_answer(
    vsock: &mut Vsock,
    connection: Connection,
    frames: &[u8],
    sent: usize,
) -> Option<usize> {
    let taken = vsock.send(connection, &frames[sent..]);
    let sent = sent + taken;
    if sent == frames.len() {
        vsock.close(connection);
        return None;
    }
    if taken == 0 && vsock.guest_finished(connection) {
        vsock.reset(connection);
        return None;
    }
    Some(sent)
}

/// The most presses and releases that the host types a text with, which are
/// those of 15 keys. The guest's kernel takes each from the keyboard at once,
/// with the `SYN_REPORT` after it, and keeps 64 events for the compositor to
/// read. It drops them all when that many wait, and the host can't tell when
/// the compositor reads some.
pub const MAX_TYPED: usize = 30;

/// Why the host doesn't carry out a computer-use tool.
#[derive(Debug, PartialEq, Eq)]
pub enum Unfit {
    /// It can't be carried out, for this reason.
    Refused(String),
    /// The text to type has a character that the host has no key for, or
    /// takes more than [`MAX_TYPED`], so the guest's compositor types it, as
    /// [`ToGuest::NoKey`] asks it to.
    NoKey,
}

impl From<String> for Unfit {
    fn from(reason: String) -> Self {
        Self::Refused(reason)
    }
}

/// The reports that carry out a computer-use tool other than a screenshot,
/// each for the keyboard or the pointer, with the keys of `layout`, or why
/// the host doesn't carry it out: a point outside the screen, a click's count
/// other than 1, 2, or 3, a key name or a character with no key, or a text
/// that takes too many. A screenshot has none.
pub fn computer_reports(
    request: &Computer,
    layout: &Layout,
) -> Result<Vec<(Kind, Vec<InputEvent>)>, Unfit> {
    let event = |kind, code, value| InputEvent { kind, code, value };
    let to = |at: &Point| -> Result<(Kind, Vec<InputEvent>), Unfit> {
        if u32::from(at.x) >= WIDTH || u32::from(at.y) >= HEIGHT {
            let reason = format!(
                "({}, {}) is outside the {WIDTH} by {HEIGHT} screen",
                at.x, at.y
            );
            return Err(reason.into());
        }
        let moved = [
            event(EV_ABS, ABS_X, i32::from(at.x)),
            event(EV_ABS, ABS_Y, i32::from(at.y)),
        ];
        Ok((Kind::Pointer, moved.to_vec()))
    };
    let button = |code, value| (Kind::Pointer, vec![event(EV_KEY, code, value)]);
    let each_key = |events: Vec<InputEvent>| {
        (events.into_iter())
            .map(|event| (Kind::Keyboard, vec![event]))
            .collect()
    };
    Ok(match request {
        Computer::Screenshot => Vec::new(),
        Computer::PointerMove(at) => vec![to(at)?],
        Computer::Click {
            at,
            button: which,
            count,
        } => {
            let moved = to(at)?;
            if !(1..=3).contains(count) {
                let reason = format!("a click's count is 1, 2, or 3, not {count}");
                return Err(reason.into());
            }
            let code = match which {
                Button::Left => BTN_LEFT,
                Button::Middle => BTN_MIDDLE,
                Button::Right => BTN_RIGHT,
            };
            let clicks = (0..*count).flat_map(|_| [button(code, 1), button(code, 0)]);
            [moved].into_iter().chain(clicks).collect()
        }
        Computer::Drag { from, to: end } => vec![
            to(from)?,
            button(BTN_LEFT, 1),
            to(end)?,
            button(BTN_LEFT, 0),
        ],
        Computer::Scroll { at, dx, dy } => {
            let moved = to(at)?;
            // A wheel's step down is a negative one, as evdev counts it.
            let steps = [(REL_HWHEEL, i32::from(*dx)), (REL_WHEEL, -i32::from(*dy))];
            let turned: Vec<InputEvent> = (steps.into_iter())
                .filter(|(_, value)| *value != 0)
                .map(|(code, value)| event(EV_REL, code, value))
                .collect();
            let turned = (!turned.is_empty()).then_some((Kind::Pointer, turned));
            [moved].into_iter().chain(turned).collect()
        }
        Computer::Key(keys) => each_key(layout.key_events(keys)?),
        Computer::Type(text) => {
            let events = (layout.type_events(text))
                .filter(|events| events.len() <= MAX_TYPED)
                .ok_or(Unfit::NoKey)?;
            each_key(events)
        }
    })
}

/// The release in a guest's `Ready` frame. It reaches the user's terminal, so
/// it must hold only printable characters.
fn printable(release: &[u8]) -> Option<String> {
    (!release.is_empty() && release.iter().all(u8::is_ascii_graphic))
        .then(|| String::from_utf8_lossy(release).into_owned())
}

impl<F: FnMut(FromGuest), I: Line> Bus for Machine<'_, F, I> {
    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        if let Some(offset) = init_offset(address) {
            let (disk, interrupt) = &mut self.init;
            if disk.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            return;
        }
        let Some((slot, offset)) = device_offset(address) else {
            return;
        };
        if let Some((disk, interrupt)) = slot.checked_sub(1).and_then(|at| self.disks.get_mut(at)) {
            if disk.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            return;
        }
        let share = slot.checked_sub(1 + self.disks.len());
        if let Some((device, interrupt, server)) = share.and_then(|at| self.shares.get_mut(at))
            && let Some(relay) = self.relays.get_mut(*server)
        {
            if device.write(self.memory, offset, data, relay) {
                interrupt.pulse();
            }
            return;
        }
        if slot == 1 + self.disks.len() + self.shares.len()
            && let Some((device, interrupt)) = self.net.as_mut()
        {
            if device.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            return;
        }
        if slot == self.display_slot()
            && let Some((device, interrupt)) = self.display.as_mut()
        {
            let drawn = device.drawn();
            if device.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            if device.drawn() != drawn
                && let Some((_, Computing::Settling(settling))) = &mut self.computing
            {
                settling.drawn(self.clock.now());
            }
            return;
        }
        let input = slot.checked_sub(self.display_slot() + 1);
        if let Some((device, interrupt)) = input.and_then(|at| self.inputs.get_mut(at)) {
            if device.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            // The device may have room now for the rest of a request, which
            // has an end, and then for what waits.
            if matches!(self.computing, Some((_, Computing::Pressing(_)))) {
                self.serve_requests();
                if self.vsock.service(self.memory) {
                    self.interrupt.pulse();
                }
            }
            self.pass_events();
            return;
        }
        if slot == self.mem_slot()
            && let Some((device, interrupt)) = self.mem.as_mut()
        {
            if device.write(self.memory, offset, data) {
                interrupt.pulse();
            }
            return;
        }
        if slot != 0 {
            return;
        }
        let mut interrupt = self.vsock.write(self.memory, offset, data);
        self.run_host();
        self.pass_input();
        self.pass_events();
        self.serve_execs();
        self.serve_requests();
        interrupt |= self.vsock.service(self.memory);
        if interrupt {
            self.interrupt.pulse();
        }
    }

    fn woken(&mut self) {
        if let Some((device, interrupt)) = self.net.as_mut()
            && device.service(self.memory)
        {
            interrupt.pulse();
        }
        // A connection may have ended since the guest last wrote to the device.
        self.accept();
        self.pass_input();
        self.pass_events();
        self.serve_execs();
        self.serve_requests();
        if self.vsock.service(self.memory) {
            self.interrupt.pulse();
        }
    }

    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        if let Some(offset) = init_offset(address) {
            return self.init.0.read(offset, data);
        }
        match device_offset(address) {
            Some((0, offset)) => self.vsock.read(offset, data),
            Some((slot, offset)) if slot <= self.disks.len() => {
                self.disks[slot - 1].0.read(offset, data);
            }
            Some((slot, offset)) if slot <= self.disks.len() + self.shares.len() => {
                self.shares[slot - 1 - self.disks.len()]
                    .0
                    .read(offset, data);
            }
            Some((slot, offset))
                if slot == 1 + self.disks.len() + self.shares.len()
                    && let Some((device, _)) = &self.net =>
            {
                device.read(offset, data);
            }
            Some((slot, offset))
                if slot == self.display_slot()
                    && let Some((device, _)) = &self.display =>
            {
                device.read(offset, data);
            }
            Some((slot, offset))
                if let Some((device, _)) = (slot.checked_sub(self.display_slot() + 1))
                    .and_then(|at| self.inputs.get(at)) =>
            {
                device.read(offset, data);
            }
            Some((slot, offset)) if slot == self.mem_slot() => match &self.mem {
                Some((device, _)) => device.read(offset, data),
                None => data.fill(0xff),
            },
            _ => data.fill(0xff),
        }
    }
}

impl<F, I> Machine<'_, F, I> {
    /// The display device's slot, which comes after the network device's.
    fn display_slot(&self) -> usize {
        1 + self.disks.len() + self.shares.len() + usize::from(self.net.is_some())
    }

    /// The virtio-mem device's slot, which comes after the input devices'.
    fn mem_slot(&self) -> usize {
        self.display_slot() + usize::from(self.display.is_some()) + self.inputs.len()
    }
}

/// Where in the init's disk's registers an address falls, if it does.
fn init_offset(address: u64) -> Option<u64> {
    (address.checked_sub(INIT_DEVICE.address)).filter(|offset| *offset < DEVICE_SIZE)
}

/// Which device slot an address falls in, and where in it.
fn device_offset(address: u64) -> Option<(usize, u64)> {
    let offset = address.checked_sub(DEVICE_ADDRESS)?;
    let slot = usize::try_from(offset / DEVICE_SIZE).ok()?;
    (slot <= MAX_DEVICES).then_some((slot, offset % DEVICE_SIZE))
}

/// Runs the guest's init until the machine powers off. Returns only if the
/// power-off itself fails.
#[cfg(target_os = "linux")]
pub fn init() -> io::Result<()> {
    guest::run(&mut Linux, &mut Host)
}

/// The guest is Linux, so its init never runs on macOS.
#[cfg(target_os = "macos")]
pub fn init() -> io::Result<()> {
    Err(crate::not_on_macos())
}

/// What the init does so far: it sets the clock, reports ready, and serves the
/// host until it hangs up.
#[cfg(target_os = "linux")]
struct Host;

#[cfg(target_os = "linux")]
impl Channel for Host {
    fn next_event(&mut self) -> io::Result<Event> {
        let mut channel = linux::connect_to_host(PORT)?;
        guest::clock::set(&mut channel).map_err(protocol_failed)?;
        let release = fs::read(RELEASE_FILE)?;
        ToHost::Ready(release.trim_ascii().to_vec())
            .write(&mut channel)
            .map_err(protocol_failed)?;
        let save_lock =
            |file: &guest::protocol::GuestFile| crate::adapter::claude::save_lock(&file.path);
        agent::serve(
            &mut channel,
            Some(linux::connect_to_host),
            resolved,
            save_lock,
        )
        .map_err(protocol_failed)?;
        // The host hangs up only once it has what the init last sent. Until
        // then the guest's kernel can still hold it, queued for a worker
        // that the power-off never runs.
        crate::runs::wait_for_hang_up(&channel);
        Ok(Event::PowerOff)
    }
}

/// What `file` holds when it holds `contents` and the run's working
/// directory resolves to `directory`, from the adapter.
#[cfg(target_os = "linux")]
fn resolved(
    file: &guest::protocol::GuestFile,
    contents: &[u8],
    directory: &[u8],
) -> Option<Vec<u8>> {
    crate::adapter::resolved_file(&file.path, &file.contents, contents, directory)
}

#[cfg(target_os = "linux")]
fn protocol_failed(error: guest::protocol::ProtocolError) -> io::Error {
    io::Error::other(format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use guest::protocol::Call;
    use guest::protocol::Exec as ExecRequest;
    use guest::protocol::Tool;
    use std::cell::{Cell, RefCell};
    use std::os::unix::net::{UnixDatagram, UnixStream};
    use std::rc::Rc;
    use std::time::Instant;
    use vmm::deadline::STEP;
    use vmm::gpu::QUIET;
    use vmm::input::{EV_LED, EV_SYN, LED_CAPSL, SYN_REPORT};

    fn layer(digest: &str) -> Layer {
        Layer {
            digest: digest.to_owned(),
            disk: Box::new(Vec::new()),
        }
    }

    /// The init's disk, and then the devices at the first `count` slots, each
    /// with its address and line written out.
    fn slots(count: usize) -> Vec<loader::Device> {
        [
            (0xcfff_f000, 3),
            (0xd000_0000, 5),
            (0xd000_1000, 6),
            (0xd000_2000, 7),
            (0xd000_3000, 8),
            (0xd000_4000, 9),
        ][..=count]
            .iter()
            .map(|&(address, line)| loader::Device { address, line })
            .collect()
    }

    #[test]
    fn a_machine_without_layers_has_only_its_init_s_disk_and_the_vsock_device() {
        assert_eq!(
            kernel_arguments(&[], 0, false, false, false).unwrap(),
            (ARGUMENTS.to_owned(), slots(1))
        );
    }

    #[test]
    fn the_kernel_starts_the_init_from_its_first_disk() {
        for desktop in [false, true] {
            let layers = [layer("a1")];
            let (arguments, devices) = kernel_arguments(&layers, 0, true, desktop, false).unwrap();
            let words: Vec<&str> = arguments.split(' ').collect();
            let init = format!("init={INIT_PATH}");
            for word in ["root=/dev/vda", "rootfstype=erofs", &init] {
                assert!(words.contains(&word), "{arguments}");
            }
            assert_eq!(devices[0], INIT_DEVICE);
        }
    }

    #[test]
    fn each_layer_gets_the_next_slot_and_line_and_keeps_its_place() {
        let top = "b".repeat(64);
        let layers = [layer("a1"), layer(&top)];
        let (arguments, devices) = kernel_arguments(&layers, 0, false, false, false).unwrap();
        let name = &top[..root::NAME_LEN];
        assert_eq!(arguments, format!("{ARGUMENTS} ap.layers=a1,{name}"));
        assert_eq!(devices, slots(3));
        assert_eq!(root::order(&arguments), ["a1", name]);
    }

    #[test]
    fn the_last_device_takes_the_kernel_s_last_line() {
        let most: Vec<Layer> = (0..MAX_DEVICES).map(|_| layer("ab")).collect();
        let stack = |count: usize| vec!["ab"; count].join(",");
        let last = loader::Device {
            address: 0xd001_2000,
            line: 23,
        };
        let (arguments, devices) = kernel_arguments(&most, 0, false, false, false).unwrap();
        assert_eq!(arguments, format!("{ARGUMENTS} ap.layers={}", stack(18)));
        assert_eq!((devices.len(), devices.last()), (20, Some(&last)));
        let too_many: Vec<Layer> = (0..=MAX_DEVICES).map(|_| layer("ab")).collect();
        let error = kernel_arguments(&too_many, 0, false, false, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("at most 18 layers and shares"), "{error}");
        let error = kernel_arguments(&most, 1, false, false, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("this one has 19"), "{error}");
        // The network device takes the last slot.
        let error = kernel_arguments(&most, 0, true, false, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("at most 17 layers and shares for now, and this one has 18"),
            "{error}"
        );
        let (arguments, devices) = kernel_arguments(&most[1..], 0, true, false, false).unwrap();
        assert_eq!(arguments, format!("{ARGUMENTS} ap.layers={}", stack(17)));
        assert_eq!((devices.len(), devices.last()), (20, Some(&last)));
        // So do the desktop's devices, after the network device: three on
        // x86_64, plus virtio-mem on arm64.
        let desktop_most = if cfg!(target_arch = "aarch64") {
            13
        } else {
            14
        };
        let error = kernel_arguments(&most[..desktop_most + 1], 0, true, true, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("at most {desktop_most} layers and shares")),
            "{error}"
        );
        let (arguments, devices) =
            kernel_arguments(&most[..desktop_most], 0, true, true, false).unwrap();
        assert_eq!(
            arguments,
            format!(
                "{ARGUMENTS} ap.layers={} ap.memory=2147483648 \
                 ap.compositor=/usr/lib/ap/compositor",
                stack(desktop_most)
            )
        );
        assert_eq!((devices.len(), devices.last()), (20, Some(&last)));
    }

    #[test]
    fn only_a_machine_with_a_desktop_has_its_slots() {
        let expected = if cfg!(target_arch = "aarch64") { 5 } else { 4 };
        assert_eq!(
            kernel_arguments(&[], 0, false, true, false).unwrap(),
            (
                format!("{ARGUMENTS} ap.memory=2147483648 ap.compositor=/usr/lib/ap/compositor"),
                slots(expected)
            )
        );
    }

    #[test]
    fn each_share_gets_a_slot_and_line_after_the_layers() {
        assert_eq!(
            kernel_arguments(&[], 2, false, false, false).unwrap(),
            (ARGUMENTS.to_owned(), slots(3))
        );
        assert_eq!(
            kernel_arguments(&[layer("a1")], 1, false, false, false).unwrap(),
            (format!("{ARGUMENTS} ap.layers=a1"), slots(3))
        );
    }

    #[test]
    fn a_digest_that_could_break_the_command_line_is_refused() {
        for digest in ["", "a b", "a,b", "a=b"] {
            assert!(
                kernel_arguments(&[layer(digest)], 0, false, false, false).is_err(),
                "{digest:?}"
            );
        }
    }

    #[test]
    fn an_address_names_its_slot_and_offset() {
        assert_eq!(device_offset(DEVICE_ADDRESS), Some((0, 0)));
        assert_eq!(device_offset(DEVICE_ADDRESS + 0x1070), Some((1, 0x70)));
        assert_eq!(
            device_offset(DEVICE_ADDRESS + MAX_DEVICES as u64 * DEVICE_SIZE + 0xfff),
            Some((MAX_DEVICES, 0xfff))
        );
        assert_eq!(
            device_offset(DEVICE_ADDRESS + (MAX_DEVICES as u64 + 1) * DEVICE_SIZE),
            None
        );
        assert_eq!(device_offset(DEVICE_ADDRESS - 1), None);
        assert_eq!(init_offset(DEVICE_ADDRESS), None);
        assert_eq!(init_offset(DEVICE_ADDRESS - 1), Some(0xfff));
        assert_eq!(init_offset(INIT_DEVICE.address), Some(0));
        assert_eq!(init_offset(INIT_DEVICE.address - 1), None);
    }

    #[test]
    fn a_machine_has_the_memory_spec_md_gives_a_run() {
        assert_eq!(MEMORY, 512 * 1024 * 1024);
    }

    #[test]
    fn only_a_machine_with_a_desktop_maps_more_than_it_boots_with() {
        assert_eq!(mapped_memory(false), MEMORY);
        assert_eq!(mapped_memory(true), DESKTOP_MEMORY);
        const { assert!(DESKTOP_MEMORY > MEMORY) };
    }

    #[test]
    fn a_desktop_s_memory_ends_below_the_devices_in_whole_blocks() {
        const BLOCK: usize = 128 << 20;
        const { assert!(DESKTOP_MEMORY as u64 <= DEVICE_ADDRESS) };
        assert_eq!(DESKTOP_MEMORY % BLOCK, 0);
        assert_eq!(MEMORY % BLOCK, 0);
    }

    #[test]
    fn too_many_layers_fail_before_a_vm_starts() {
        let guest = || Guest {
            kernel: Cow::Borrowed(&[]),
            init: Box::new(b"init".to_vec()),
            files: &[],
            layers: (0..=MAX_DEVICES).map(|_| layer("ab")).collect(),
            request: None,
            deadline: Deadline::after(Duration::from_secs(1)),
            confine: false,
            input: None,
        };
        let failed = |result: Result<Option<u8>, Error>| matches!(result, Err(Error::Failed(reason)) if reason.contains("at most"));
        assert!(failed(boot(guest(), |_| {})));
        assert!(failed(boot_sharing(guest(), None, |_| {})));
        assert!(failed(boot_linked(guest(), None, None, |_| {})));
        assert!(failed(boot_desktop(guest(), None, &mut None, |_| {})));
    }

    #[test]
    fn ap_boot_runs_its_command_or_only_reports_ready() {
        assert_eq!(bare_request(&[]), None);
        assert_eq!(
            bare_request(&[b"true".to_vec()]),
            Some(ToGuest::Run {
                argv: vec![b"true".to_vec()]
            })
        );
    }

    /// A writer whose bytes the test reads after handing it away.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Shared {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn ap_boot_prints_the_release_only_without_a_command_and_filters_output() {
        for print_release in [true, false] {
            let (stdout, stderr) = (Shared::default(), Shared::default());
            let mut print = bare_output(print_release, stdout.clone(), stderr.clone());
            print(Report::Ready("6.1.0"));
            print(Report::Stdout(b"a\x1b]52;c;aGk=\x07b"));
            print(Report::Stderr(b"c\x1b[21td"));
            let release: &[u8] = if print_release { b"6.1.0\n" } else { b"" };
            assert_eq!(stdout.bytes(), [release, b"ab"].concat());
            assert_eq!(stderr.bytes(), b"cd");
        }
    }

    #[test]
    fn a_relay_writes_every_piece_in_order_and_finishes_once_they_are_written() {
        let (seen, written) = mpsc::channel();
        let start = Instant::now();
        let mut relay = Relay::start(Deadline::after(Duration::from_secs(10)), move |report| {
            if let FromGuest::Report(Report::Stdout(bytes)) = report {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a slow writer, which finishing waits for, is what this test is about"
                )]
                thread::sleep(Duration::from_millis(1));
                seen.send(bytes.to_vec()).unwrap();
            }
        });
        let pieces = 0..(OUTPUT_WINDOW as u8 * 3);
        for piece in pieces.clone() {
            relay.send(Piece::Stdout(vec![piece]));
        }
        relay.finish();
        let written: Vec<Vec<u8>> = written.try_iter().collect();
        assert_eq!(written, pieces.map(|piece| vec![piece]).collect::<Vec<_>>());
        assert!(start.elapsed() < Duration::from_secs(5));
        // With nothing unwritten, finishing doesn't wait.
        relay.finish();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_reader_that_stops_reading_holds_the_relay_only_until_its_timeout() {
        let (release, released) = mpsc::channel::<()>();
        let (seen, written) = mpsc::channel();
        // Longer than a step, so the wait takes more than one.
        let timeout = STEP + STEP / 2;
        let start = Instant::now();
        let mut relay = Relay::start(Deadline::after(timeout), move |report| {
            if let FromGuest::Report(Report::Stdout(bytes)) = report {
                if bytes == [0] {
                    let _ = released.recv();
                }
                seen.send(bytes.to_vec()).unwrap();
            }
        });
        // One more than the window, which waits, and is dropped at the timeout.
        for piece in 0..=OUTPUT_WINDOW as u8 {
            relay.send(Piece::Stdout(vec![piece]));
        }
        let waited = start.elapsed();
        assert!(waited >= timeout, "{waited:?}");
        relay.finish();
        assert!(start.elapsed() < timeout * 10, "{:?}", start.elapsed());
        release.send(()).unwrap();
        let mut got: Vec<Vec<u8>> = (0..OUTPUT_WINDOW)
            .map(|_| written.recv_timeout(Duration::from_secs(10)).unwrap())
            .collect();
        // The writer ends once the relay is gone, with nothing more to write.
        drop(relay);
        got.extend(written.iter());
        let window: Vec<Vec<u8>> = (0..OUTPUT_WINDOW as u8).map(|piece| vec![piece]).collect();
        assert_eq!(got, window);
    }

    #[test]
    fn a_request_frame_reads_back_as_the_request() {
        let request = ToGuest::Run {
            argv: vec![b"echo".to_vec(), b"hi".to_vec()],
        };
        let frame = request_frame(&request).unwrap();
        assert_eq!(ToGuest::read(&mut frame.as_slice()).unwrap(), Some(request));
    }

    fn header(length: usize) -> Vec<u8> {
        (length as u32).to_le_bytes().to_vec()
    }

    #[test]
    fn a_frame_is_complete_once_its_body_has_arrived() {
        for session in [false, true] {
            assert!(!frame_is_complete(&[], session));
            assert!(!frame_is_complete(&[3, 0, 0], session));
            assert!(!frame_is_complete(
                &[header(3), vec![1, 2]].concat(),
                session
            ));
            assert!(frame_is_complete(
                &[header(3), vec![1, 2, 3]].concat(),
                session
            ));
            assert!(frame_is_complete(
                &[header(3), vec![1, 2, 3, 4]].concat(),
                session
            ));
            assert!(frame_is_complete(&header(0), session));
            // Nothing waits for a body larger than a frame may hold.
            assert!(!frame_is_complete(&header(MAX_BODY), session));
            assert!(frame_is_complete(&header(u32::MAX as usize), session));
        }
        assert!(frame_is_complete(&header(MAX_BODY + 1), false));
    }

    /// The first bytes of a frame that holds `message`.
    fn frame_of(message: ToHost) -> Vec<u8> {
        let mut frame = Vec::new();
        message.write(&mut frame).unwrap();
        frame
    }

    // In a session, the host waits for the whole of one of the harness's
    // ACP messages, which may be longer than any other frame, and for no
    // longer frame.
    #[test]
    fn a_session_waits_for_a_whole_acp_message_and_for_no_longer_frame() {
        let message = frame_of(ToHost::Acp(vec![b'x'; MAX_ACP]));
        assert!(!frame_is_complete(&message[..HEADER_SIZE], true));
        assert!(!frame_is_complete(&message[..message.len() - 1], true));
        assert!(frame_is_complete(&message, true));
        assert!(frame_is_complete(&message[..HEADER_SIZE], false));
        assert!(frame_is_complete(&header(2 + MAX_ACP), true));
    }

    #[test]
    fn a_release_reaches_the_terminal_only_when_printable() {
        assert_eq!(printable(b"6.1.0-ap"), Some("6.1.0-ap".to_owned()));
        for release in [&b""[..], b"6.1 x", b"6.1\x1b", "6.1é".as_bytes()] {
            assert_eq!(printable(release), None, "{release:?}");
        }
    }

    #[test]
    fn input_queues_keys_a_stop_and_each_commands_frames() {
        let input = Input::new([-1, -1]);
        let key = ToGuest::Input(b"k".to_vec());
        input.send(&key).unwrap();
        assert_eq!(*lock(&input.keys), request_frame(&key).unwrap());
        input.terminate().unwrap();
        assert_eq!(
            *lock(&input.stops),
            request_frame(&ToGuest::Terminate).unwrap()
        );
        // A window's request to open the display goes the same way.
        input.open_display().unwrap();
        let stops = [ToGuest::Terminate, ToGuest::OpenDisplay];
        assert_eq!(*lock(&input.stops), frames(&stops));
        // So does your keymap, in parts that each fit a frame, and then an
        // empty part. An empty keymap is that part alone.
        lock(&input.stops).clear();
        let keymap = vec![b'k'; MAX_OUTPUT + 1];
        input.keymap(&keymap).unwrap();
        input.keymap(&[]).unwrap();
        // And the layout of it you select.
        input.select_layout(2, 16).unwrap();
        // A keymap that the desktop has already doesn't go again, and leaves
        // the layout selected. The layout does, with the locks.
        input.keymap(&[]).unwrap();
        input.select_layout(2, 16).unwrap();
        let parts = [
            ToGuest::Keymap(keymap[..MAX_OUTPUT].to_vec()),
            ToGuest::Keymap(b"k".to_vec()),
            ToGuest::Keymap(Vec::new()),
            ToGuest::Keymap(Vec::new()),
            ToGuest::Layout {
                index: 2,
                locked: 16,
            },
            ToGuest::Layout {
                index: 2,
                locked: 16,
            },
        ];
        assert_eq!(*lock(&input.stops), frames(&parts));
        assert!(input.keymap(&vec![b'k'; MAX_KEYMAP + 1]).is_err());

        let exec = ToGuest::Exec(ExecRequest {
            argv: vec![b"ls".to_vec()],
            terminal: None,
        });
        // Nothing reaches a command that hasn't started.
        input.send_exec(7, &key).unwrap();
        assert!(input.execs().is_empty());
        input.send_exec(7, &exec).unwrap();
        input.send_exec(7, &exec).unwrap();
        input.send_exec(7, &key).unwrap();
        let frames = [request_frame(&exec).unwrap(), request_frame(&key).unwrap()];
        assert_eq!(input.execs()[&7].frames, frames);

        input.execs().get_mut(&7).unwrap().unread = 2;
        input.exec_taken(7);
        assert_eq!(input.execs()[&7].unread, 1);
        assert!(!input.execs()[&7].hung_up);
        input.exec_hung_up(7);
        assert!(input.execs()[&7].hung_up);
    }

    /// An interrupt line that records each pulse.
    struct TestLine(u32, Rc<RefCell<Vec<u32>>>);

    impl Line for TestLine {
        fn pulse(&self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    /// What the machine reported, owned.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Ready(String),
        Stdout(Vec<u8>),
        Stderr(Vec<u8>),
        Exec(u32, ToHost),
        ExecTook(u32),
        Open(Vec<u8>),
        Call(u32, Option<Call>),
        Acp(Vec<u8>),
        LeftOut,
        Model(Vec<u8>),
    }

    type Reports<'a> = Box<dyn FnMut(FromGuest) + 'a>;

    const QUEUE_SELECT: u64 = 0x030;
    const QUEUE_NUM: u64 = 0x038;
    const QUEUE_READY: u64 = 0x044;
    const QUEUE_NOTIFY: u64 = 0x050;
    const STATUS: u64 = 0x070;
    const QUEUE_DESC: u64 = 0x080;
    const QUEUE_DRIVER: u64 = 0x090;
    const QUEUE_DEVICE: u64 = 0x0a0;
    const DEVICE_ID: u64 = 0x008;
    const DRIVER_OK: u32 = 4;
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;
    const RX: u16 = 0;
    const TX: u16 = 1;
    const SIZE: u16 = 64;
    const TX_DATA: u64 = 0x10_0000;
    const RX_DATA: u64 = 0x20_0000;
    const RX_BUFFER: u32 = 4096;
    const PACKET_HEADER: usize = 44;
    const OP_REQUEST: u16 = 1;
    const OP_RST: u16 = 3;
    const OP_SHUTDOWN: u16 = 4;
    const OP_RW: u16 = 5;
    const OP_CREDIT_UPDATE: u16 = 6;
    const SHUTDOWN_RECEIVE: u32 = 1;
    const SHUTDOWN_BOTH: u32 = 3;

    /// How many connections the vsock device takes at a time.
    const VSOCK_CONNECTIONS: usize = 64;

    /// The guest port of the init's connection.
    const INIT: u32 = 5000;
    /// The guest ports of the connections for keys.
    const KEYS: u32 = 5001;
    const MORE_KEYS: u32 = 5002;
    /// The guest port of a connection for a command beside the harness.
    const COMMAND: u32 = 5003;
    /// The guest ports of the connections that ask to open a URL.
    const OPENING: u32 = 5004;
    const MORE_OPENING: u32 = 5005;
    /// The guest ports of the connections that ask for a computer-use tool.
    const COMPUTING: u32 = 5006;
    const MORE_COMPUTING: u32 = 5007;
    const LAST_COMPUTING: u32 = 5008;
    /// The guest ports of the connections that ask to call an agent.
    const CALLING: u32 = 5009;
    const MORE_CALLING: u32 = 5010;

    fn table(queue: u16) -> u64 {
        0x1_0000 * (u64::from(queue) + 1)
    }

    fn available(queue: u16) -> u64 {
        table(queue) + 0x1000
    }

    fn used(queue: u16) -> u64 {
        table(queue) + 0x2000
    }

    fn memory() -> GuestMemory {
        GuestMemory::new(1 << 23).unwrap()
    }

    fn no_parts() -> Parts {
        Parts {
            init: Block::new(b"init".to_vec(), b"init", INIT_READ_AHEAD).unwrap(),
            disks: Vec::new(),
            shares: Vec::new(),
            net: None,
            display: None,
            inputs: Vec::new(),
            mem: None,
            relays: Vec::new(),
        }
    }

    /// A clock that a test moves by hand, and the time the machine last
    /// asked its alarm for.
    struct Hands {
        now: Cell<Instant>,
        alarm: Cell<Option<Instant>>,
    }

    struct HandClock(Rc<Hands>);

    impl Clock for HandClock {
        fn now(&self) -> Instant {
            self.0.now.get()
        }

        fn wake_at(&self, at: Option<Instant>) {
            self.0.alarm.set(at);
        }
    }

    /// A fake guest, which drives the machine's vsock device as Linux's
    /// driver would, and keeps what the host sent on each of its ports.
    struct Driver<'a> {
        machine: Machine<'a, Reports<'a>, TestLine>,
        hands: Rc<Hands>,
        seen: Rc<RefCell<Vec<Seen>>>,
        pulses: Rc<RefCell<Vec<u32>>>,
        tx_published: u16,
        rx_published: u16,
        rx_seen: u16,
        bytes: BTreeMap<u32, Vec<u8>>,
        ops: BTreeMap<u32, Vec<u16>>,
        /// How many bytes the guest says it takes on a connection, in all.
        room: u32,
    }

    impl<'a> Driver<'a> {
        fn new(
            memory: &'a GuestMemory,
            parts: Parts,
            request: Option<&ToGuest>,
            input: Option<&'a Input>,
        ) -> Self {
            let seen = Rc::new(RefCell::new(Vec::new()));
            let pulses = Rc::new(RefCell::new(Vec::new()));
            let into = Rc::clone(&seen);
            let reports: Reports<'a> = Box::new(move |from_guest: FromGuest| {
                into.borrow_mut().push(match from_guest {
                    FromGuest::Report(Report::Ready(release)) => Seen::Ready(release.to_owned()),
                    FromGuest::Report(Report::Stdout(bytes)) => Seen::Stdout(bytes.to_vec()),
                    FromGuest::Report(Report::Stderr(bytes)) => Seen::Stderr(bytes.to_vec()),
                    FromGuest::Report(Report::Exec(id, message)) => Seen::Exec(id, message.clone()),
                    FromGuest::Report(Report::ExecTook(id)) => Seen::ExecTook(id),
                    FromGuest::Report(Report::Open(url)) => Seen::Open(url.to_vec()),
                    FromGuest::Report(Report::Call(id, call)) => Seen::Call(id, call.clone()),
                    FromGuest::Acp(message) => Seen::Acp(message.to_vec()),
                    FromGuest::LeftOut => Seen::LeftOut,
                    FromGuest::Model(model) => Seen::Model(model.to_vec()),
                });
            });
            let lines = Rc::clone(&pulses);
            let hands = Rc::new(Hands {
                now: Cell::new(Instant::now()),
                alarm: Cell::new(None),
            });
            let machine = Machine::new(
                memory,
                move |line| TestLine(line, Rc::clone(&lines)),
                parts,
                (
                    request.map(|request| request_frame(request).unwrap()),
                    turns(request),
                ),
                input,
                reports,
                Box::new(HandClock(Rc::clone(&hands))),
            );
            let mut driver = Driver {
                machine,
                hands,
                seen,
                pulses,
                tx_published: 0,
                rx_published: 0,
                rx_seen: 0,
                bytes: BTreeMap::new(),
                ops: BTreeMap::new(),
                room: 1 << 20,
            };
            driver.start_vsock();
            driver
        }

        /// Sets up the vsock device's queues, and starts it.
        fn start_vsock(&mut self) {
            for queue in 0..3 {
                self.set(QUEUE_SELECT, u32::from(queue));
                self.set(QUEUE_NUM, u32::from(SIZE));
                self.set(QUEUE_DESC, table(queue) as u32);
                self.set(QUEUE_DRIVER, available(queue) as u32);
                self.set(QUEUE_DEVICE, used(queue) as u32);
                self.set(QUEUE_READY, 1);
            }
            self.set(STATUS, DRIVER_OK);
            self.post_rx(0..SIZE);
        }

        /// Resets the vsock device, and starts it again with empty queues.
        fn reset_vsock(&mut self) {
            self.set(STATUS, 0);
            for ring in [available(RX), used(RX), available(TX), used(TX)] {
                self.memory().write(ring + 2, &[0; 2]).unwrap();
            }
            (self.tx_published, self.rx_published, self.rx_seen) = (0, 0, 0);
            self.start_vsock();
        }

        /// Opens as many connections to the host's `to` as the vsock device
        /// takes at a time, from ports that no other connection uses.
        fn connect_all(&mut self, to: u32) {
            for port in 0..VSOCK_CONNECTIONS as u32 {
                self.connect(6000 + port, to);
            }
        }

        fn memory(&self) -> &GuestMemory {
            self.machine.memory
        }

        /// Writes a register of the device in `slot`.
        fn set_in(&mut self, slot: u64, offset: u64, value: u32) {
            let address = DEVICE_ADDRESS + slot * DEVICE_SIZE + offset;
            self.machine.mmio_write(address, &value.to_le_bytes());
        }

        /// Reads a register of the device in `slot`.
        fn get_in(&mut self, slot: u64, offset: u64) -> u32 {
            let mut value = [0; 4];
            let address = DEVICE_ADDRESS + slot * DEVICE_SIZE + offset;
            self.machine.mmio_read(address, &mut value);
            u32::from_le_bytes(value)
        }

        fn set(&mut self, offset: u64, value: u32) {
            self.set_in(0, offset, value);
        }

        /// Starts the device in `slot`, with its queue `queue`, whose tables
        /// are a page apart from `table` on.
        fn start_in(&mut self, slot: u64, queue: u32, table: u32) {
            for (offset, value) in [
                (QUEUE_SELECT, queue),
                (QUEUE_NUM, u32::from(SIZE)),
                (QUEUE_DESC, table),
                (QUEUE_DRIVER, table + 0x1000),
                (QUEUE_DEVICE, table + 0x2000),
                (QUEUE_READY, 1),
                (STATUS, DRIVER_OK),
            ] {
                self.set_in(slot, offset, value);
            }
        }

        /// Fills the screen of a [`desktop`] with noise, whose PNG is longer
        /// than what the vsock device holds and the guest has room for.
        fn draw_noise(&mut self) {
            const DISPLAY: u64 = 2;
            const TABLE: u64 = 0x30_0000;
            const RING: u64 = TABLE + 0x1000;
            const REQUEST: u64 = TABLE + 0x3000;
            const ANSWER: u64 = TABLE + 0x4000;
            const BACKING: u64 = 0x40_0000;
            const OK_NODATA: u32 = 0x1100;
            let words = |words: &[u32]| -> Vec<u8> {
                words.iter().flat_map(|word| word.to_le_bytes()).collect()
            };
            let mut noise = 1_u32;
            let pixels: Vec<u32> = (0..WIDTH * HEIGHT)
                .map(|_| {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    noise
                })
                .collect();
            self.memory().write(BACKING, &words(&pixels)).unwrap();
            self.start_in(DISPLAY, 0, TABLE as u32);
            self.descriptor_at(TABLE, 1, (ANSWER, 24), WRITE, 0);
            let size = WIDTH * HEIGHT * 4;
            let commands: [(u32, &[u32]); 5] = [
                // Create resource 1, back it, and put it on the scanout.
                (0x0101, &[1, 2, WIDTH, HEIGHT]),
                (0x0106, &[1, 1, BACKING as u32, 0, size, 0]),
                (0x0103, &[0, 0, WIDTH, HEIGHT, 0, 1]),
                // Transfer its pixels, and flush them.
                (0x0105, &[0, 0, WIDTH, HEIGHT, 0, 0, 1, 0]),
                (0x0104, &[0, 0, WIDTH, HEIGHT, 1, 0]),
            ];
            for (sent, (kind, body)) in (0_u16..).zip(commands) {
                let request = words(&[&[kind, 0, 0, 0, 0, 0], body].concat());
                self.memory().write(REQUEST, &request).unwrap();
                self.descriptor_at(TABLE, 0, (REQUEST, request.len() as u32), NEXT, 1);
                let slot = RING + 4 + u64::from(sent) * 2;
                self.memory().write(slot, &0_u16.to_le_bytes()).unwrap();
                let published = (sent + 1).to_le_bytes();
                self.memory().write(RING + 2, &published).unwrap();
                self.set_in(DISPLAY, QUEUE_NOTIFY, 0);
                let mut answer = [0; 4];
                self.memory().read(ANSWER, &mut answer).unwrap();
                assert_eq!(u32::from_le_bytes(answer), OK_NODATA, "{kind:#x}");
            }
        }

        fn descriptor(
            &self,
            queue: u16,
            index: u16,
            address: u64,
            len: u32,
            flags: u16,
            next: u16,
        ) {
            self.descriptor_at(table(queue), index, (address, len), flags, next);
        }

        /// Offers the device in `slot`, which [`Driver::start_in`] started
        /// with `table`, a buffer of an event for each of its queue's
        /// places, after `rounds` offers like it.
        fn offer_events(&mut self, slot: u64, table: u32, rounds: u16) {
            let (table, available) = (u64::from(table), u64::from(table) + 0x1000);
            for index in 0..SIZE {
                let buffer = table + 0x3000 + u64::from(index) * 8;
                self.descriptor_at(table, index, (buffer, 8), WRITE, 0);
                let at = available + 4 + u64::from(index) * 2;
                self.memory().write(at, &index.to_le_bytes()).unwrap();
            }
            let published = (rounds + 1) * SIZE;
            self.memory()
                .write(available + 2, &published.to_le_bytes())
                .unwrap();
            self.set_in(slot, QUEUE_NOTIFY, 0);
        }

        /// Starts the device in `slot`, and takes each event it has, until
        /// it has no more.
        fn take_events(&mut self, slot: u64) -> Vec<InputEvent> {
            // Tables of its own, because each queue's counts start at 0.
            let table = 0x40_0000 + slot as u32 * 0x1_0000;
            self.start_in(slot, 0, table);
            let mut events = Vec::new();
            for round in 0.. {
                self.offer_events(slot, table, round);
                let mut used = [0; 2];
                let at = u64::from(table) + 0x2000 + 2;
                self.memory().read(at, &mut used).unwrap();
                let new = u16::from_le_bytes(used) - round * SIZE;
                for index in 0..new {
                    let mut event = [0; InputEvent::BYTES];
                    let buffer = u64::from(table) + 0x3000 + u64::from(index) * 8;
                    self.memory().read(buffer, &mut event).unwrap();
                    events.push(InputEvent::from_bytes(event));
                }
                if new < SIZE {
                    break;
                }
            }
            events
        }

        /// Turns the keyboard's Caps Lock LED on or off, as the guest's
        /// kernel does, after it did `before` times.
        fn light_caps_lock(&mut self, on: bool, before: u16) {
            const STATUS_QUEUE: u32 = 1;
            const TABLE: u64 = 0x50_0000;
            if before == 0 {
                self.start_in(KEYBOARD, STATUS_QUEUE, TABLE as u32);
            }
            let event = InputEvent {
                kind: EV_LED,
                code: LED_CAPSL,
                value: i32::from(on),
            };
            let (available, buffer) = (TABLE + 0x1000, TABLE + 0x3000);
            self.memory().write(buffer, &event.to_bytes()).unwrap();
            self.descriptor_at(TABLE, 0, (buffer, InputEvent::BYTES as u32), 0, 0);
            // Each entry of the ring is 0, that one buffer's.
            let published = (before + 1).to_le_bytes();
            self.memory().write(available + 2, &published).unwrap();
            self.set_in(KEYBOARD, QUEUE_NOTIFY, STATUS_QUEUE);
        }

        /// Writes the descriptor `index` of the queue whose table is at
        /// `table`, for the buffer at an address, of a length.
        fn descriptor_at(
            &self,
            table: u64,
            index: u16,
            (address, len): (u64, u32),
            flags: u16,
            next: u16,
        ) {
            let at = table + u64::from(index) * 16;
            let memory = self.memory();
            memory.write(at, &address.to_le_bytes()).unwrap();
            memory.write(at + 8, &len.to_le_bytes()).unwrap();
            memory.write(at + 12, &flags.to_le_bytes()).unwrap();
            memory.write(at + 14, &next.to_le_bytes()).unwrap();
        }

        /// Gives the device these receive buffers, and notifies it.
        fn post_rx(&mut self, heads: impl IntoIterator<Item = u16>) {
            for head in heads {
                let address = RX_DATA + u64::from(head) * u64::from(RX_BUFFER);
                self.descriptor(RX, head, address, RX_BUFFER, WRITE, 0);
                let slot = u64::from(self.rx_published % SIZE);
                self.memory()
                    .write(available(RX) + 4 + slot * 2, &head.to_le_bytes())
                    .unwrap();
                self.rx_published = self.rx_published.wrapping_add(1);
            }
            let published = self.rx_published.to_le_bytes();
            self.memory().write(available(RX) + 2, &published).unwrap();
            self.set(QUEUE_NOTIFY, u32::from(RX));
            self.collect();
        }

        /// Keeps what the device has written to the receive buffers, and
        /// gives each buffer back.
        fn collect(&mut self) {
            let mut heads = Vec::new();
            loop {
                let mut index = [0; 2];
                self.memory().read(used(RX) + 2, &mut index).unwrap();
                if self.rx_seen == u16::from_le_bytes(index) {
                    break;
                }
                let at = used(RX) + 4 + u64::from(self.rx_seen % SIZE) * 8;
                let mut element = [0; 8];
                self.memory().read(at, &mut element).unwrap();
                let head = u16::from_le_bytes([element[0], element[1]]);
                let len = u32::from_le_bytes(element[4..].try_into().unwrap()) as usize;
                let address = RX_DATA + u64::from(head) * u64::from(RX_BUFFER);
                let mut packet = vec![0; len];
                self.memory().read(address, &mut packet).unwrap();
                let port = u32::from_le_bytes(packet[20..24].try_into().unwrap());
                let op = u16::from_le_bytes([packet[30], packet[31]]);
                if op == OP_RW {
                    let payload = &packet[PACKET_HEADER..];
                    self.bytes
                        .entry(port)
                        .or_default()
                        .extend_from_slice(payload);
                } else {
                    self.ops.entry(port).or_default().push(op);
                }
                self.rx_seen = self.rx_seen.wrapping_add(1);
                heads.push(head);
            }
            if !heads.is_empty() {
                self.post_rx(heads);
            }
        }

        /// Sends one packet from `port` to the host's `to`.
        fn packet(&mut self, port: u32, to: u32, op: u16, flags: u32, payload: &[u8]) {
            self.queue_packet(port, to, op, flags, payload);
            self.set(QUEUE_NOTIFY, u32::from(TX));
            self.collect();
        }

        /// Puts a packet like [`Driver::packet`]'s in the queue, and doesn't
        /// tell the device yet.
        fn queue_packet(&mut self, port: u32, to: u32, op: u16, flags: u32, payload: &[u8]) {
            let mut header = Vec::with_capacity(PACKET_HEADER);
            header.extend_from_slice(&GUEST_CID.to_le_bytes());
            header.extend_from_slice(&2u64.to_le_bytes());
            header.extend_from_slice(&port.to_le_bytes());
            header.extend_from_slice(&to.to_le_bytes());
            header.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            header.extend_from_slice(&1u16.to_le_bytes());
            header.extend_from_slice(&op.to_le_bytes());
            header.extend_from_slice(&flags.to_le_bytes());
            header.extend_from_slice(&self.room.to_le_bytes());
            header.extend_from_slice(&0u32.to_le_bytes());
            self.memory().write(TX_DATA, &header).unwrap();
            self.memory().write(TX_DATA + 4096, payload).unwrap();
            self.descriptor(TX, 0, TX_DATA, PACKET_HEADER as u32, NEXT, 1);
            self.descriptor(TX, 1, TX_DATA + 4096, payload.len() as u32, 0, 0);
            let slot = u64::from(self.tx_published % SIZE);
            self.memory()
                .write(available(TX) + 4 + slot * 2, &0u16.to_le_bytes())
                .unwrap();
            self.tx_published = self.tx_published.wrapping_add(1);
            let published = self.tx_published.to_le_bytes();
            self.memory().write(available(TX) + 2, &published).unwrap();
        }

        fn connect(&mut self, port: u32, to: u32) {
            self.packet(port, to, OP_REQUEST, 0, &[]);
        }

        /// Sends these messages from `port` in one packet.
        fn say(&mut self, port: u32, to: u32, messages: &[ToHost]) {
            let mut bytes = Vec::new();
            for message in messages {
                message.write(&mut bytes).unwrap();
            }
            self.packet(port, to, OP_RW, 0, &bytes);
        }

        fn woken(&mut self) {
            self.machine.woken();
            self.collect();
        }

        fn now(&self) -> Instant {
            self.hands.now.get()
        }

        /// The time the machine asked its alarm for, which only it clears.
        fn alarm(&self) -> Option<Instant> {
            self.hands.alarm.get()
        }

        /// Moves the clock to the alarm's time, and wakes the machine, as
        /// the alarm would.
        fn ring(&mut self) {
            let at = self.hands.alarm.take().expect("an alarm");
            self.hands.now.set(at);
            self.woken();
        }

        /// What the host sent `port`, since this was last asked.
        fn received(&mut self, port: u32) -> Vec<u8> {
            self.bytes.remove(&port).unwrap_or_default()
        }

        fn shut_down(&self, port: u32) -> bool {
            self.ops
                .get(&port)
                .is_some_and(|ops| ops.contains(&OP_SHUTDOWN))
        }

        fn was_reset(&self, port: u32) -> bool {
            self.ops.get(&port).is_some_and(|ops| ops.contains(&OP_RST))
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.borrow_mut().drain(..).collect()
        }
    }

    fn frames(messages: &[ToGuest]) -> Vec<u8> {
        messages
            .iter()
            .flat_map(|message| request_frame(message).unwrap())
            .collect()
    }

    fn ready() -> ToHost {
        ToHost::Ready(b"6.1.0".to_vec())
    }

    fn run() -> ToGuest {
        ToGuest::Run {
            argv: vec![b"true".to_vec()],
        }
    }

    #[test]
    fn the_init_reports_ready_and_a_machine_with_no_request_hangs_up() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), None, None);
        driver.connect(INIT, PORT);
        // A frame after the hang-up is never read.
        driver.say(INIT, PORT, &[ready(), ToHost::Stdout(b"late".to_vec())]);
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);
        assert!(driver.shut_down(INIT));
        assert_eq!(driver.machine.outcome(Stop::Shutdown, false).unwrap(), None);
    }

    #[test]
    fn the_request_follows_ready_and_the_command_reports_until_it_exits() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        assert_eq!(driver.received(INIT), b"");
        driver.say(INIT, PORT, &[ready()]);
        assert_eq!(driver.received(INIT), frames(&[run()]));
        // A frame may arrive in pieces, and several in one.
        let mut output = Vec::new();
        ToHost::Stdout(b"out".to_vec()).write(&mut output).unwrap();
        driver.packet(INIT, PORT, OP_RW, 0, &output[..3]);
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);
        driver.packet(INIT, PORT, OP_RW, 0, &output[3..]);
        let rest = [ToHost::Stderr(b"err".to_vec()), ToHost::Exited(3)];
        driver.say(INIT, PORT, &rest);
        let expected = [Seen::Stdout(b"out".to_vec()), Seen::Stderr(b"err".to_vec())];
        assert_eq!(driver.seen(), expected);
        assert!(driver.shut_down(INIT));
        assert_eq!(
            driver.machine.outcome(Stop::Shutdown, true).unwrap(),
            Some(3)
        );
    }

    fn harness(session_files: Option<guest::protocol::SessionFiles>) -> Start {
        Start {
            argv: vec![b"harness".to_vec()],
            env: Vec::new(),
            directory: b"/".to_vec(),
            shares: Vec::new(),
            files: Vec::new(),
            absent_files: Vec::new(),
            authority: Vec::new(),
            transcripts: None,
            servers: None,
            session_files,
            replay: None,
            prompt: None,
            terminal: None,
        }
    }

    fn session() -> ToGuest {
        ToGuest::Session(
            harness(None),
            guest::protocol::Driver::PassThrough(Default::default()),
        )
    }

    /// Sends `bytes` from the init's connection in packets of at most 32
    /// KiB.
    fn say_in_parts(driver: &mut Driver, bytes: &[u8]) {
        for part in bytes.chunks(32 << 10) {
            driver.packet(INIT, PORT, OP_RW, 0, part);
        }
    }

    #[test]
    fn a_session_s_acp_messages_come_whole_in_order() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&session()), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        assert_eq!(driver.received(INIT), frames(&[session()]));
        let long = vec![b'x'; 2 * MAX_BODY];
        let mut sent = frame_of(ToHost::Acp(long.clone()));
        sent.extend(frame_of(ToHost::Stderr(b"err".to_vec())));
        sent.extend(frame_of(ToHost::Acp(b"{}".to_vec())));
        say_in_parts(&mut driver, &sent);
        let expected = [
            Seen::Ready("6.1.0".to_owned()),
            Seen::Acp(long),
            Seen::Stderr(b"err".to_vec()),
            Seen::Acp(b"{}".to_vec()),
        ];
        assert_eq!(driver.seen(), expected);
        driver.say(INIT, PORT, &[ToHost::Exited(0)]);
        assert_eq!(
            driver.machine.outcome(Stop::Shutdown, true).unwrap(),
            Some(0)
        );
    }

    #[test]
    fn a_session_takes_model_reports_and_a_non_session_refuses_them() {
        let session_memory = memory();
        let mut driver = Driver::new(&session_memory, no_parts(), Some(&session()), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        driver.say(
            INIT,
            PORT,
            &[
                ToHost::Model(b"claude-opus-5-5".to_vec()),
                ToHost::Exited(0),
            ],
        );
        assert_eq!(
            driver.seen(),
            [
                Seen::Ready("6.1.0".to_owned()),
                Seen::Model(b"claude-opus-5-5".to_vec()),
            ]
        );
        assert_eq!(
            driver.machine.outcome(Stop::Shutdown, true).unwrap(),
            Some(0)
        );

        let non_session_memory = memory();
        let mut non_session = Driver::new(&non_session_memory, no_parts(), Some(&run()), None);
        non_session.connect(INIT, PORT);
        non_session.say(INIT, PORT, &[ready()]);
        non_session.say(INIT, PORT, &[ToHost::Model(b"claude-opus-5-5".to_vec())]);
        assert_eq!(non_session.seen(), [Seen::Ready("6.1.0".to_owned())]);
        assert!(non_session.shut_down(INIT));
        assert!(non_session.machine.outcome(Stop::Shutdown, true).is_err());
    }

    #[test]
    fn a_run_whose_session_file_is_read_takes_its_messages() {
        let request = ToGuest::Start(harness(Some(guest::protocol::SessionFiles {
            directory: b"/sessions".to_vec(),
            format: guest::protocol::SessionFormat::PassThrough,
        })));
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&request), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        let long = vec![b'x'; 2 * MAX_BODY];
        let mut sent = frame_of(ToHost::Acp(long.clone()));
        sent.extend(frame_of(ToHost::LeftOut));
        sent.extend(frame_of(ToHost::Exited(0)));
        say_in_parts(&mut driver, &sent);
        let expected = [
            Seen::Ready("6.1.0".to_owned()),
            Seen::Acp(long),
            Seen::LeftOut,
        ];
        assert_eq!(driver.seen(), expected);
        assert_eq!(
            driver.machine.outcome(Stop::Shutdown, true).unwrap(),
            Some(0)
        );
    }

    #[test]
    fn a_run_takes_nothing_that_its_request_didn_t_ask_for() {
        let followed = ToGuest::Start(harness(Some(guest::protocol::SessionFiles {
            directory: b"/sessions".to_vec(),
            format: guest::protocol::SessionFormat::PassThrough,
        })));
        let unfollowed = ToGuest::Start(harness(None));
        for (request, message) in [
            (run(), ToHost::Acp(b"{}".to_vec())),
            (run(), ToHost::LeftOut),
            (unfollowed.clone(), ToHost::Acp(b"{}".to_vec())),
            (unfollowed, ToHost::LeftOut),
            (followed, ToHost::Model(b"model".to_vec())),
            (session(), ToHost::LeftOut),
        ] {
            let memory = memory();
            let mut driver = Driver::new(&memory, no_parts(), Some(&request), None);
            driver.connect(INIT, PORT);
            driver.say(INIT, PORT, &[ready()]);
            driver.say(INIT, PORT, std::slice::from_ref(&message));
            let ready = [Seen::Ready("6.1.0".to_owned())];
            assert_eq!(driver.seen(), ready, "{message:?}");
            assert!(driver.shut_down(INIT));
            assert!(driver.machine.outcome(Stop::Shutdown, true).is_err());
        }
    }

    // spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
    #[test]
    fn a_failed_command_ends_the_machine_with_its_reason_escaped() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.say(
            INIT,
            PORT,
            &[ready(), ToHost::Failed("no\x1b[31m\u{202e}\n".into())],
        );
        assert!(driver.shut_down(INIT));
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        assert_eq!(error.to_string(), r"no\u{1b}[31m\u{202e}\u{a}");
    }

    /// The failure of a machine whose guest sent `messages`, and what it
    /// reported.
    fn failure(request: Option<&ToGuest>, messages: &[ToHost]) -> (String, Vec<Seen>) {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), request, None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, messages);
        assert!(driver.shut_down(INIT));
        let seen = driver.seen();
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        (error.to_string(), seen)
    }

    #[test]
    fn anything_but_ready_first_is_a_failure() {
        for first in [
            ToHost::Stdout(b"x".to_vec()),
            ToHost::Stderr(b"x".to_vec()),
            ToHost::Exited(0),
            ToHost::Failed(b"x".to_vec()),
        ] {
            for request in [None, Some(&run())] {
                let (error, seen) = failure(request, &[first.clone(), ready()]);
                assert_eq!(error, "the guest's init didn't report ready", "{first:?}");
                assert_eq!(seen, [], "{first:?}");
            }
        }
        let (error, seen) = failure(Some(&run()), &[ready(), ready()]);
        assert_eq!(error, "the guest's init didn't report ready");
        assert_eq!(seen, [Seen::Ready("6.1.0".to_owned())]);
    }

    #[test]
    fn the_init_gets_the_host_s_time_until_it_is_ready() {
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        let before = now();
        driver.say(INIT, PORT, &[ToHost::AskTime, ToHost::AskTime]);
        let after = now();
        let received = driver.received(INIT);
        let mut answers = received.as_slice();
        for _ in 0..2 {
            let answer = ToGuest::read(&mut answers).unwrap();
            assert!(
                matches!(answer, Some(ToGuest::Time(time)) if before <= time && time <= after),
                "{answer:?}, from {before:?} to {after:?}"
            );
        }
        assert_eq!(answers, b"");

        driver.say(INIT, PORT, &[ready(), ToHost::AskTime]);
        assert!(driver.shut_down(INIT));
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        assert_eq!(error.to_string(), "the guest's init didn't report ready");
    }

    #[test]
    fn a_guest_that_asks_for_the_time_and_won_t_receive_it_is_a_failure() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.packet(INIT, PORT, OP_SHUTDOWN, SHUTDOWN_RECEIVE, &[]);
        driver.say(INIT, PORT, &[ToHost::AskTime]);
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        assert_eq!(error.to_string(), "can't send the time to the guest");
    }

    #[test]
    fn a_release_with_controls_is_a_failure() {
        let (error, seen) = failure(None, &[ToHost::Ready(b"6.1\x1b[2J".to_vec())]);
        assert_eq!(error, "the guest reported an invalid release");
        assert_eq!(seen, []);
    }

    #[test]
    fn a_request_the_guest_won_t_receive_is_a_failure() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.packet(INIT, PORT, OP_SHUTDOWN, SHUTDOWN_RECEIVE, &[]);
        driver.say(INIT, PORT, &[ready()]);
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        assert_eq!(error.to_string(), "can't send the command to the guest");
    }

    #[test]
    fn a_second_connection_to_the_init_s_port_is_closed() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), None, None);
        driver.connect(INIT, PORT);
        driver.connect(INIT + 100, PORT);
        assert!(driver.shut_down(INIT + 100));
        assert!(!driver.shut_down(INIT));
        driver.say(INIT, PORT, &[ready()]);
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);
    }

    #[test]
    fn the_vsock_device_interrupts_on_its_own_line_when_it_answers() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), None, None);
        driver.pulses.borrow_mut().clear();
        driver.connect(INIT, PORT);
        assert_eq!(*driver.pulses.borrow(), [LINE]);
    }

    #[test]
    fn the_machine_ends_as_its_guest_did() {
        let memory = memory();
        let outcome = |stop, ready, status, failure: Option<&str>, wants_status| {
            let mut machine = Driver::new(&memory, no_parts(), None, None).machine;
            machine.ready = ready;
            machine.status = status;
            machine.failure = failure.map(str::to_owned);
            match machine.outcome(stop, wants_status) {
                Ok(status) => Ok(status),
                Err(Error::TimedOut) => Err("timed out".to_owned()),
                Err(error) => Err(error.to_string()),
            }
        };
        assert_eq!(
            outcome(Stop::Shutdown, true, Some(2), None, true),
            Ok(Some(2))
        );
        assert_eq!(outcome(Stop::Shutdown, true, None, None, false), Ok(None));
        let unfinished = Err("the guest powered off before its command finished".to_owned());
        assert_eq!(outcome(Stop::Shutdown, true, None, None, true), unfinished);
        let unready = Err("the guest powered off before its init reported ready".to_owned());
        assert_eq!(outcome(Stop::Shutdown, false, None, None, false), unready);
        let failed = Err("why".to_owned());
        assert_eq!(
            outcome(Stop::Shutdown, true, Some(0), Some("why"), true),
            failed
        );
        let timed_out = Err("timed out".to_owned());
        assert_eq!(
            outcome(Stop::TimedOut, true, Some(0), Some("why"), true),
            timed_out
        );
        let halted = outcome(Stop::Halted, true, Some(0), None, true).unwrap_err();
        assert!(halted.contains("stopped unexpectedly: Halted"), "{halted}");
    }

    /// A run's machine with its harness started and its keys' connection
    /// open.
    fn started<'a>(memory: &'a GuestMemory, input: &'a Input) -> Driver<'a> {
        let mut driver = Driver::new(memory, no_parts(), Some(&run()), Some(input));
        driver.connect(INIT, PORT);
        driver.connect(KEYS, KEYS_PORT);
        driver.say(INIT, PORT, &[ready()]);
        assert_eq!(driver.received(INIT), frames(&[run()]));
        driver
    }

    #[test]
    fn keys_and_a_stop_wait_until_the_harness_was_asked_to_start() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let key = ToGuest::Input(b"k".to_vec());
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), Some(&input));
        // A second connection for keys is closed, even before the init's.
        driver.connect(KEYS, KEYS_PORT);
        driver.connect(MORE_KEYS, KEYS_PORT);
        driver.connect(INIT, PORT);
        assert!(driver.shut_down(MORE_KEYS));
        assert!(!driver.shut_down(INIT));
        input.send(&key).unwrap();
        input.terminate().unwrap();
        driver.woken();
        assert_eq!(driver.received(KEYS), b"");
        assert_eq!(driver.received(INIT), b"");

        driver.say(INIT, PORT, &[ready()]);
        driver.woken();
        assert_eq!(driver.received(KEYS), frames(std::slice::from_ref(&key)));
        assert_eq!(driver.received(INIT), frames(&[run(), ToGuest::Terminate]));
        assert!(lock(&input.keys).is_empty());

        driver.say(INIT, PORT, &[ToHost::Exited(0)]);
        input.send(&key).unwrap();
        driver.woken();
        assert_eq!(driver.received(KEYS), b"");
    }

    #[test]
    fn keys_wait_for_the_init_even_without_a_request() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, no_parts(), None, Some(&input));
        driver.connect(INIT, PORT);
        driver.connect(KEYS, KEYS_PORT);
        input.send(&ToGuest::Input(b"k".to_vec())).unwrap();
        driver.woken();
        assert_eq!(driver.received(KEYS), b"");
    }

    fn exec() -> ToGuest {
        ToGuest::Exec(ExecRequest {
            argv: vec![b"ls".to_vec()],
            terminal: None,
        })
    }

    /// A run's machine with the command `7` started beside its harness.
    fn executing<'a>(memory: &'a GuestMemory, input: &'a Input) -> Driver<'a> {
        let mut driver = started(memory, input);
        driver.connect(COMMAND, EXEC_PORT);
        input.send_exec(7, &exec()).unwrap();
        driver.woken();
        assert_eq!(driver.received(COMMAND), frames(&[exec()]));
        assert_eq!(
            driver.seen(),
            [Seen::Ready("6.1.0".to_owned()), Seen::ExecTook(7)]
        );
        driver
    }

    #[test]
    fn a_command_beside_the_harness_gets_its_input_and_reports_until_it_exits() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = executing(&memory, &input);
        let typed = ToGuest::Input(b"in".to_vec());
        input.send_exec(7, &typed).unwrap();
        driver.woken();
        assert_eq!(driver.received(COMMAND), frames(&[typed]));
        assert_eq!(driver.seen(), [Seen::ExecTook(7)]);

        let output = [ToHost::Stdout(b"o".to_vec()), ToHost::Stderr(b"e".to_vec())];
        driver.say(COMMAND, EXEC_PORT, &output);
        driver.woken();
        let expected = [
            Seen::Exec(7, ToHost::Stdout(b"o".to_vec())),
            Seen::Exec(7, ToHost::Stderr(b"e".to_vec())),
        ];
        assert_eq!(driver.seen(), expected);
        for _ in &output {
            input.exec_taken(7);
        }

        driver.say(COMMAND, EXEC_PORT, &[ToHost::Exited(4)]);
        driver.woken();
        assert_eq!(driver.seen(), [Seen::Exec(7, ToHost::Exited(4))]);
        assert!(driver.shut_down(COMMAND));
        assert!(!driver.was_reset(COMMAND));
        assert!(input.execs().is_empty());
    }

    /// The guest gives a port below 1024 to root alone, so a connection from
    /// one is the init's, and the agent can't answer an app from any other.
    #[test]
    fn a_tool_for_an_app_goes_only_to_the_init() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        // The agent offers connections first, on each port, and a command's
        // connection takes no tool either.
        driver.connect(1024, TOOL_PORT);
        driver.connect(COMMAND, TOOL_PORT);
        driver.connect(COMMAND + 100, EXEC_PORT);
        assert!(driver.was_reset(1024));
        assert!(driver.was_reset(COMMAND));
        let tool = ToGuest::Tool(Tool::Host(Computer::Screenshot));
        input.send_exec(7, &tool).unwrap();
        driver.woken();
        assert_eq!(driver.received(COMMAND + 100), b"");
        assert_eq!(driver.seen(), []);

        driver.connect(1023, TOOL_PORT);
        driver.woken();
        assert_eq!(driver.received(1023), frames(&[tool]));
        assert_eq!(driver.seen(), [Seen::ExecTook(7)]);
        let answer = [ToHost::Stdout(b"answer".to_vec()), ToHost::Exited(0)];
        driver.say(1023, TOOL_PORT, &answer);
        driver.woken();
        assert_eq!(driver.seen(), answer.map(|message| Seen::Exec(7, message)));

        // And a command takes no connection of the init's for a tool.
        driver.connect(1022, TOOL_PORT);
        input.send_exec(8, &exec()).unwrap();
        driver.woken();
        assert_eq!(driver.received(1022), b"");
        assert_eq!(driver.received(COMMAND + 100), frames(&[exec()]));
    }

    #[test]
    fn a_command_s_output_waits_for_room_in_its_window() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = executing(&memory, &input);
        let output = vec![ToHost::Stdout(b"o".to_vec()); EXEC_WINDOW + 2];
        driver.say(COMMAND, EXEC_PORT, &output);
        driver.woken();
        let one = || Seen::Exec(7, ToHost::Stdout(b"o".to_vec()));
        assert_eq!(driver.seen().len(), EXEC_WINDOW);
        input.exec_taken(7);
        driver.woken();
        assert_eq!(driver.seen(), [one()]);
        driver.woken();
        assert_eq!(driver.seen(), []);
    }

    // spec(PORT): When the harness exits, the run's end waits for what the server sent on each forwarded connection to reach your client, for 5 seconds at most.
    #[test]
    fn a_forwarded_connection_is_hung_up_on_only_once_the_client_has_its_answer() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.connect(COMMAND, EXEC_PORT);
        input.send_exec(7, &ToGuest::Connect(80)).unwrap();
        driver.woken();
        driver.seen();

        let answer = [ToHost::Stdout(b"a".to_vec()), ToHost::Stdout(b"b".to_vec())];
        driver.say(COMMAND, EXEC_PORT, &answer);
        driver.say(COMMAND, EXEC_PORT, &[ToHost::Exited(0)]);
        driver.woken();
        let [a, b] = answer.map(|message| Seen::Exec(7, message));
        assert_eq!(driver.seen(), [a, b, Seen::Exec(7, ToHost::Exited(0))]);

        // The guest holds the harness's status until the host hangs up, and
        // gets nothing more meanwhile.
        driver.received(COMMAND);
        input.send_exec(7, &ToGuest::EndOfInput).unwrap();
        for _ in 0..2 {
            assert!(!driver.shut_down(COMMAND));
            input.exec_taken(7);
            driver.woken();
        }
        assert!(driver.shut_down(COMMAND));
        assert!(!driver.was_reset(COMMAND));
        assert!(input.execs().is_empty());
        // The end was reported once.
        assert_eq!(driver.seen(), []);
        assert_eq!(driver.received(COMMAND), b"");
    }

    #[test]
    fn a_command_whose_ap_exec_is_gone_is_reset() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = executing(&memory, &input);
        input.exec_hung_up(7);
        driver.woken();
        assert!(driver.was_reset(COMMAND));
        assert!(input.execs().is_empty());
        assert_eq!(driver.seen(), []);
    }

    #[test]
    fn a_guest_that_resets_its_vsock_device_leaves_no_connections_for_commands_behind() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        for round in 0..4 {
            driver.reset_vsock();
            driver.connect_all(EXEC_PORT);
            assert_eq!(driver.machine.spares.len(), VSOCK_CONNECTIONS, "{round}");
        }
    }

    #[test]
    fn a_command_or_a_tool_gets_no_connection_that_the_guest_ended_before_it() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        let tool = ToGuest::Tool(Tool::Host(Computer::Screenshot));
        for (id, from, to, request) in [(7, COMMAND, EXEC_PORT, exec()), (8, 1023, TOOL_PORT, tool)]
        {
            driver.connect(from, to);
            driver.packet(from, to, OP_SHUTDOWN, SHUTDOWN_BOTH, &[]);
            // The device takes another on the same port once the host let go.
            driver.connect(from, to);
            driver.seen();
            input.send_exec(id, &request).unwrap();
            driver.woken();
            assert_eq!(driver.received(from), frames(&[request]));
            assert_eq!(driver.seen(), [Seen::ExecTook(id)]);
        }
    }

    #[test]
    fn a_command_gets_no_connection_whose_end_the_device_read_as_the_host_woke() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.connect(COMMAND, EXEC_PORT);
        driver.seen();
        driver.queue_packet(COMMAND, EXEC_PORT, OP_SHUTDOWN, SHUTDOWN_BOTH, &[]);
        // The guest writes nothing more to the device before the command.
        driver.machine.woken();
        // The command waits until the guest opens another.
        input.send_exec(7, &exec()).unwrap();
        driver.woken();
        assert_eq!(driver.seen(), []);
        driver.connect(COMMAND, EXEC_PORT);
        assert_eq!(driver.received(COMMAND), frames(&[exec()]));
        assert_eq!(driver.seen(), [Seen::ExecTook(7)]);
    }

    #[test]
    fn a_command_after_a_vsock_reset_gets_a_connection_opened_after_it() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.connect(COMMAND, EXEC_PORT);
        driver.seen();
        driver.reset_vsock();
        // The command waits until the guest opens another.
        input.send_exec(7, &exec()).unwrap();
        driver.woken();
        assert_eq!(driver.seen(), []);
        driver.connect(COMMAND, EXEC_PORT);
        assert_eq!(driver.received(COMMAND), frames(&[exec()]));
        assert_eq!(driver.seen(), [Seen::ExecTook(7)]);
    }

    /// Asserts that the command `7` fails for `reason` once the guest does
    /// `end`.
    fn ends_for(end: impl Fn(&mut Driver), reason: &[u8]) {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = executing(&memory, &input);
        end(&mut driver);
        driver.woken();
        let failed = Seen::Exec(7, ToHost::Failed(reason.to_vec()));
        assert_eq!(driver.seen(), [failed]);
        assert!(input.execs().is_empty());
    }

    #[test]
    fn a_command_s_connection_that_ends_or_breaks_ends_it() {
        ends_for(
            |driver| driver.packet(COMMAND, EXEC_PORT, OP_SHUTDOWN, SHUTDOWN_BOTH, &[]),
            b"the guest closed the command's connection",
        );
        ends_for(
            |driver| driver.say(COMMAND, EXEC_PORT, &[ready()]),
            b"the guest sent a malformed message for the command",
        );
    }

    #[test]
    fn each_device_has_its_slot_and_the_line_after_the_one_before() {
        let memory = memory();
        // The peers stay open, because macOS refuses to set an option on a
        // socket whose peer has closed.
        let (share_server, _share_peer) = UnixStream::pair().unwrap();
        let (other_server, _other_peer) = UnixStream::pair().unwrap();
        let (link, _peer) = UnixDatagram::pair().unwrap();
        let parts = Parts {
            init: Block::new(b"init".to_vec(), b"init", INIT_READ_AHEAD).unwrap(),
            disks: vec![
                Block::new(vec![0; 512], b"a", LAYER_READ_AHEAD).unwrap(),
                Block::new(vec![0; 1024], b"b", LAYER_READ_AHEAD).unwrap(),
            ],
            shares: vec![0, 1, 0],
            net: Some(Net::new(link.into(), net::MAC).unwrap()),
            display: Some(Gpu::new()),
            inputs: vec![
                InputDevice::new(Kind::Keyboard),
                InputDevice::new(Kind::Pointer),
            ],
            mem: Some(Mem::new(MEMORY as u64, (DESKTOP_MEMORY - MEMORY) as u64)),
            relays: [share_server, other_server]
                .map(|server| {
                    ShareRelay::new(server.into(), Deadline::after(Duration::ZERO)).unwrap()
                })
                .into(),
        };
        let mut driver = Driver::new(&memory, parts, None, None);
        let machine = &driver.machine;
        assert_eq!(machine.init.1.0, 3);
        assert_eq!(machine.interrupt.0, LINE);
        fn lines<D>(devices: &[(D, TestLine)]) -> Vec<u32> {
            devices.iter().map(|(_, line)| line.0).collect()
        }
        assert_eq!(lines(&machine.disks), [6, 7]);
        let shares = machine.shares.iter();
        let shares: Vec<_> = shares.map(|(_, line, server)| (line.0, *server)).collect();
        assert_eq!(shares, [(8, 0), (9, 1), (10, 0)]);
        assert_eq!(machine.net.as_ref().map(|(_, line)| line.0), Some(11));
        assert_eq!(machine.display.as_ref().map(|(_, line)| line.0), Some(12));
        assert_eq!(lines(&machine.inputs), [13, 14]);
        assert_eq!(machine.mem.as_ref().map(|(_, line)| line.0), Some(15));

        // The init's disk has one sector.
        let mut sectors = [0; 4];
        let config = INIT_DEVICE.address + 0x100;
        driver.machine.mmio_read(config, &mut sectors);
        assert_eq!(u32::from_le_bytes(sectors), 1);

        // Each slot reads and writes its own device.
        let ids: Vec<u32> = (0..12).map(|slot| driver.get_in(slot, DEVICE_ID)).collect();
        assert_eq!(ids, [19, 2, 2, 26, 26, 26, 1, 16, 18, 18, 24, u32::MAX]);
        for slot in 1..=10 {
            driver.set_in(slot, STATUS, slot as u32);
        }
        let statuses: Vec<u32> = (0..=10).map(|slot| driver.get_in(slot, STATUS)).collect();
        assert_eq!(statuses, [DRIVER_OK, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }

    fn desktop() -> Parts {
        Parts {
            disks: vec![Block::new(vec![0; 512], b"a", LAYER_READ_AHEAD).unwrap()],
            display: Some(Gpu::new()),
            inputs: vec![
                InputDevice::new(Kind::Keyboard),
                InputDevice::new(Kind::Pointer),
            ],
            ..no_parts()
        }
    }

    #[test]
    fn without_a_network_device_the_desktop_takes_its_slots_and_lines() {
        let memory = memory();
        let mut driver = Driver::new(&memory, desktop(), None, None);
        let line = driver.machine.display.as_ref().map(|(_, line)| line.0);
        assert_eq!(line, Some(7));
        let lines: Vec<u32> = driver
            .machine
            .inputs
            .iter()
            .map(|(_, line)| line.0)
            .collect();
        assert_eq!(lines, [8, 9]);
        let ids: Vec<u32> = (2..6).map(|slot| driver.get_in(slot, DEVICE_ID)).collect();
        assert_eq!(ids, [16, 18, 18, u32::MAX]);
        for slot in 2..5 {
            driver.set_in(slot, STATUS, slot as u32);
            assert_eq!(driver.get_in(slot, STATUS), slot as u32);
        }
    }

    #[test]
    fn events_the_host_sends_reach_their_device_and_raise_its_line() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, desktop(), None, Some(&input));
        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        // The pointer's driver is ready, with one buffer of an event, past
        // the vsock driver's tables and data.
        let (table, available, used, buffer): (u32, u32, u32, u32) =
            (0x40_0000, 0x40_1000, 0x40_2000, 0x40_3000);
        for (offset, value) in [
            (QUEUE_SELECT, 0),
            (QUEUE_NUM, 1),
            (QUEUE_DESC, table),
            (QUEUE_DRIVER, available),
            (QUEUE_DEVICE, used),
            (QUEUE_READY, 1),
            (STATUS, DRIVER_OK),
        ] {
            driver.set_in(4, offset, value);
        }
        let descriptor = [u64::from(buffer), 8 | u64::from(WRITE) << 32];
        let descriptor = descriptor.map(u64::to_le_bytes).concat();
        memory.write(u64::from(table), &descriptor).unwrap();
        memory
            .write(u64::from(available) + 2, &1_u16.to_le_bytes())
            .unwrap();
        input.send_events(Kind::Pointer, &[key]);
        driver.pulses.borrow_mut().clear();
        driver.woken();
        let mut event = [0; 16];
        memory.read(u64::from(buffer), &mut event).unwrap();
        assert_eq!(event[..8], [1, 0, 30, 0, 1, 0, 0, 0]);
        assert_eq!(event[8..], [0; 8], "its report waits for a buffer");
        assert_eq!(
            *driver.pulses.borrow(),
            [9],
            "the pointer's line, and no other"
        );
        // The keyboard has no buffers, so what it gets waits, and nothing
        // tells the guest.
        input.send_events(Kind::Keyboard, &[key]);
        driver.woken();
        assert_eq!(*driver.pulses.borrow(), [9]);
    }

    /// The slots of [`desktop`]'s keyboard and pointer.
    const KEYBOARD: u64 = 3;
    const POINTER: u64 = 4;
    const KEY_A: u16 = 30;
    const KEY_B: u16 = 48;
    const REPORT: InputEvent = InputEvent {
        kind: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    };

    fn pressed(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EV_KEY,
            code,
            value,
        }
    }

    fn moved(x: i32, y: i32) -> [InputEvent; 2] {
        [(ABS_X, x), (ABS_Y, y)].map(|(code, value)| InputEvent {
            kind: EV_ABS,
            code,
            value,
        })
    }

    const TURNED: InputEvent = InputEvent {
        kind: EV_REL,
        code: REL_WHEEL,
        value: 1,
    };

    /// Drags with a key held, for far more steps than any queue holds, over a
    /// desktop that takes nothing, and then lets go of both. Once the desktop
    /// takes events, it gets both releases, with the pointer where the drag
    /// ended. With `full`, the devices' own queues are full by then, and
    /// without it, nothing has emptied the host's.
    fn lets_go(full: bool) {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, desktop(), None, Some(&input));
        let mut send = |device, events: &[InputEvent]| {
            input.send_events(device, events);
            if full {
                driver.woken();
            }
        };
        send(Kind::Keyboard, &[pressed(KEY_A, 1)]);
        if full {
            for _ in 0..MAX_QUEUED / 4 {
                send(Kind::Keyboard, &[pressed(KEY_B, 1)]);
                send(Kind::Keyboard, &[pressed(KEY_B, 0)]);
            }
        }
        // With these two, neither queue has room for a release after as many
        // positions as fit.
        send(Kind::Pointer, &[pressed(BTN_LEFT, 1)]);
        send(Kind::Pointer, &[TURNED]);
        let last = MAX_QUEUED as i32 - 1;
        for step in 0..=last {
            send(Kind::Pointer, &moved(step, step / 2));
        }
        send(Kind::Pointer, &[pressed(BTN_LEFT, 0)]);
        send(Kind::Keyboard, &[pressed(KEY_A, 0)]);
        let waiting = input.events.lock().unwrap().room_taken();
        assert!(waiting <= MAX_QUEUED, "{waiting} places");

        driver.woken();
        let (pointer, keyboard) = (driver.take_events(POINTER), driver.take_events(KEYBOARD));
        let [x, y] = moved(last, last / 2);
        assert_eq!(
            (pointer.last_chunk(), keyboard.last_chunk()),
            (
                Some(&[x, y, REPORT, pressed(BTN_LEFT, 0), REPORT]),
                Some(&[pressed(KEY_A, 0), REPORT])
            )
        );
        let [x, y] = moved(0, 0);
        let start = [pressed(BTN_LEFT, 1), REPORT, TURNED, REPORT, x, y, REPORT];
        assert_eq!(pointer.first_chunk(), Some(&start), "the drag's start");
        assert_eq!(input.events.lock().unwrap().room_taken(), 0);
    }

    // spec(Run): While the guest takes no input, what you do in the window waits for it, and once too much waits, `ap` leaves out places that your pointer passed, and then new presses and scrolling, but never a release or your pointer's last place.
    #[test]
    fn letting_go_reaches_a_desktop_whose_events_wait_on_the_host() {
        lets_go(false);
    }

    // spec(Run): While the guest takes no input, what you do in the window waits for it, and once too much waits, `ap` leaves out places that your pointer passed, and then new presses and scrolling, but never a release or your pointer's last place.
    #[test]
    fn letting_go_reaches_a_desktop_whose_devices_are_full() {
        lets_go(true);
    }

    // spec(Run): While the guest takes no input, what you do in the window waits for it, and once too much waits, `ap` leaves out places that your pointer passed, and then new presses and scrolling, but never a release or your pointer's last place.
    #[test]
    fn letting_go_waits_even_when_no_passed_place_can_make_room() {
        let mut waiting = Waiting::default();
        for _ in 0..MAX_QUEUED {
            waiting.push(Kind::Pointer, &[TURNED]);
        }
        assert_eq!(waiting.room_taken(), MAX_QUEUED);
        // Each lets go of what the guest heard pressed before, and moves the
        // pointer. Nothing is added for a press that is left out.
        for step in 0..MAX_QUEUED as i32 {
            waiting.push(Kind::Pointer, &moved(step, step));
            waiting.push(Kind::Pointer, &[pressed(BTN_LEFT, 0)]);
            waiting.push(Kind::Keyboard, &[pressed(KEY_A, 0)]);
            waiting.push(Kind::Pointer, &[pressed(BTN_LEFT, 1)]);
            waiting.push(Kind::Keyboard, &[pressed(KEY_A, 1)]);
            waiting.push(Kind::Pointer, &[TURNED]);
        }
        let last = MAX_QUEUED as i32 - 1;
        assert_eq!(
            waiting.0[MAX_QUEUED / 2..],
            [
                (Kind::Pointer, moved(0, 0).to_vec()),
                (Kind::Pointer, vec![pressed(BTN_LEFT, 0)]),
                (Kind::Keyboard, vec![pressed(KEY_A, 0)]),
                (Kind::Pointer, moved(last, last).to_vec()),
            ]
        );
        // More than a device ever takes as one never waits.
        let mut waiting = Waiting::default();
        waiting.push(Kind::Keyboard, &[pressed(KEY_A, 0); MAX_QUEUED]);
        assert_eq!(waiting.0, []);
    }

    // spec(Run): While the guest takes no input, what you do in the window waits for it, and once too much waits, `ap` leaves out places that your pointer passed, and then new presses and scrolling, but never a release or your pointer's last place.
    #[test]
    fn a_place_the_pointer_passed_makes_room_for_a_press_and_scrolling() {
        let mut waiting = Waiting::default();
        for step in 0..MAX_QUEUED as i32 {
            waiting.push(Kind::Pointer, &moved(step, step));
        }
        waiting.push(Kind::Pointer, &[pressed(BTN_LEFT, 1)]);
        waiting.push(Kind::Pointer, &[TURNED]);
        let last = MAX_QUEUED as i32 - 1;
        assert_eq!(
            waiting.0.last_chunk(),
            Some(&[
                (Kind::Pointer, moved(last, last).to_vec()),
                (Kind::Pointer, vec![pressed(BTN_LEFT, 1)]),
                (Kind::Pointer, vec![TURNED]),
            ])
        );
        assert!(waiting.room_taken() <= MAX_QUEUED);
    }

    #[test]
    fn without_a_network_device_its_slot_is_empty() {
        let memory = memory();
        let parts = Parts {
            disks: vec![Block::new(vec![0; 512], b"a", LAYER_READ_AHEAD).unwrap()],
            ..no_parts()
        };
        let mut driver = Driver::new(&memory, parts, None, None);
        driver.set_in(2, STATUS, 1);
        assert_eq!(driver.get_in(2, DEVICE_ID), u32::MAX);
        assert_eq!(driver.get_in(1, STATUS), 0);
    }

    #[test]
    fn a_guest_access_past_its_memory_reaches_no_memory() {
        let memory = memory();
        let mut machine = Driver::new(&memory, no_parts(), None, None).machine;
        // KVM hands the VMM every access outside the memory it maps, as it
        // does a device's. A guest that adds memory past the mapping, as
        // its kernel lets it, reads all ones there, and its writes go
        // nowhere.
        for address in [memory.size() as u64, DESKTOP_MEMORY as u64] {
            machine.mmio_write(address, &[1, 2, 3, 4]);
            let mut read = [0; 4];
            machine.mmio_read(address, &mut read);
            assert_eq!(read, [0xff; 4], "at {address:#x}");
            assert!(memory.read(address, &mut read).is_err());
        }
    }

    /// What the confined process's panic says.
    const PANIC: &str = "a confined ap run panicked";

    /// The process that [`a_confined_ap_panics_under_rust_backtrace`]
    /// starts. It runs before the test harness, so that it has no thread
    /// that the filter wasn't made for.
    #[used]
    #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
    static PANICKING_PROCESS: extern "C" fn() = panicking_process;

    extern "C" fn panicking_process() {
        if !vmm::confine::panics_with(PANIC) {
            return;
        }
        vmm::confine::own_process(|| {
            confine(&[]).unwrap();
            vmm::confine::panic_status(PANIC)
        });
    }

    /// `ap run` confines itself with the user's environment, which can ask
    /// Rust for a backtrace, whose calls the filter kills it for, such as
    /// one that opens this program's file. This starts this program again,
    /// with `RUST_BACKTRACE` set, and it confines itself as `ap run` does,
    /// and panics. Only Linux runs the process before the test harness.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_confined_ap_panics_under_rust_backtrace() {
        vmm::confine::check_panic(PANIC, true);
    }

    #[test]
    fn a_request_to_open_a_url_is_reported_as_it_came_and_its_connection_closed() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        let url = b"-file:///etc/passwd\x1b[2J".to_vec();
        driver.connect(OPENING, OPEN_PORT);
        driver.say(OPENING, OPEN_PORT, &[ToHost::Open(url.clone())]);
        assert_eq!(driver.seen(), [Seen::Open(url)]);
        assert!(driver.shut_down(OPENING));
        assert!(!driver.was_reset(OPENING));
        // The next one is read as the first was.
        driver.connect(MORE_OPENING, OPEN_PORT);
        driver.say(MORE_OPENING, OPEN_PORT, &[ToHost::Open(b"b".to_vec())]);
        assert_eq!(driver.seen(), [Seen::Open(b"b".to_vec())]);
    }

    /// Asks to open a URL from [`OPENING`], stops part of the way, and returns
    /// the rest of the request.
    fn start_to_open(driver: &mut Driver) -> Vec<u8> {
        let mut frame = Vec::new();
        ToHost::Open(b"https://a.example".to_vec())
            .write(&mut frame)
            .unwrap();
        let rest = frame.split_off(5);
        driver.connect(OPENING, OPEN_PORT);
        driver.packet(OPENING, OPEN_PORT, OP_RW, 0, &frame);
        rest
    }

    #[test]
    fn one_request_to_open_a_url_is_read_at_a_time() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        let rest = start_to_open(&mut driver);
        driver.connect(MORE_OPENING, OPEN_PORT);
        assert!(driver.was_reset(MORE_OPENING));
        assert_eq!(driver.seen(), []);
        driver.packet(OPENING, OPEN_PORT, OP_RW, 0, &rest);
        assert_eq!(driver.seen(), [Seen::Open(b"https://a.example".to_vec())]);
    }

    // spec(Run): A program in the guest that starts to ask to open a URL, and hasn't finished asking 5 seconds later, is refused, so it blocks other requests to open one for 5 seconds at most.
    #[test]
    fn a_request_to_open_a_url_that_never_finishes_arriving_is_reset_at_the_limit() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        let started = driver.now();
        assert_eq!(driver.alarm(), None);
        start_to_open(&mut driver);
        assert_eq!(ARRIVAL, Duration::from_secs(5));
        assert_eq!(driver.alarm(), Some(started + ARRIVAL));
        // Waking early changes nothing.
        driver
            .hands
            .now
            .set(started + ARRIVAL - Duration::from_nanos(1));
        driver.woken();
        assert!(!driver.was_reset(OPENING));
        assert_eq!(driver.alarm(), Some(started + ARRIVAL));
        driver.ring();
        assert!(driver.was_reset(OPENING));
        assert_eq!(driver.alarm(), None);
        driver.connect(MORE_OPENING, OPEN_PORT);
        driver.say(MORE_OPENING, OPEN_PORT, &[ToHost::Open(b"b".to_vec())]);
        assert_eq!(driver.seen(), [Seen::Open(b"b".to_vec())]);
        assert!(!driver.was_reset(MORE_OPENING));
        assert_eq!(driver.alarm(), None);
    }

    #[test]
    fn a_computer_use_request_does_not_move_the_limit_on_a_request_to_open_a_url() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        driver.seen();
        let started = driver.now();
        start_to_open(&mut driver);
        // The screen settles before the limit, which still comes after it.
        ask(&mut driver, COMPUTING, Computer::PointerMove(at(1, 1)));
        assert_eq!(driver.alarm(), Some(started + QUIET));
        driver.ring();
        assert_eq!(driver.received(COMPUTING), frames(&[ToGuest::Done]));
        assert!(!driver.was_reset(OPENING));
        assert_eq!(driver.alarm(), Some(started + ARRIVAL));
        // Another tool's screen would settle only after the limit.
        let sent = started + ARRIVAL - Duration::from_nanos(1);
        driver.hands.now.set(sent);
        ask(&mut driver, MORE_COMPUTING, Computer::PointerMove(at(2, 2)));
        assert_eq!(driver.alarm(), Some(started + ARRIVAL));
        driver.ring();
        assert!(driver.was_reset(OPENING));
        assert_eq!(driver.received(MORE_COMPUTING), []);
        assert_eq!(driver.alarm(), Some(sent + QUIET));
        driver.ring();
        assert_eq!(driver.received(MORE_COMPUTING), frames(&[ToGuest::Done]));
        assert_eq!(driver.alarm(), None);
    }

    #[test]
    fn a_connection_to_open_a_url_that_sends_anything_else_is_reset() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        driver.connect(OPENING, OPEN_PORT);
        driver.say(OPENING, OPEN_PORT, &[ToHost::Stdout(b"x".to_vec())]);
        assert!(driver.was_reset(OPENING));
        driver.connect(MORE_OPENING, OPEN_PORT);
        let oversized = ((MAX_BODY + 1) as u32).to_le_bytes();
        driver.packet(MORE_OPENING, OPEN_PORT, OP_RW, 0, &oversized);
        assert!(driver.was_reset(MORE_OPENING));
        assert_eq!(driver.seen(), []);
        // Nothing reached the init's connection, and the run goes on.
        assert!(!driver.shut_down(INIT));
    }

    #[test]
    fn a_request_to_open_a_url_on_the_init_s_connection_is_refused() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        driver.say(INIT, PORT, &[ToHost::Open(b"https://a.example".to_vec())]);
        assert_eq!(driver.seen(), []);
        let error = driver.machine.outcome(Stop::Shutdown, true).unwrap_err();
        assert_eq!(error.to_string(), "the guest's init didn't report ready");
    }

    #[test]
    fn a_request_to_open_a_url_before_the_harness_runs_or_after_is_reset() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), Some(&input));
        driver.connect(INIT, PORT);
        driver.connect(OPENING, OPEN_PORT);
        driver.say(
            OPENING,
            OPEN_PORT,
            &[ToHost::Open(b"https://a.example".to_vec())],
        );
        assert!(driver.was_reset(OPENING));
        driver.say(INIT, PORT, &[ready()]);
        driver.say(INIT, PORT, &[ToHost::Exited(0)]);
        driver.connect(MORE_OPENING, OPEN_PORT);
        driver.say(
            MORE_OPENING,
            OPEN_PORT,
            &[ToHost::Open(b"https://a.example".to_vec())],
        );
        assert!(driver.was_reset(MORE_OPENING));
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);
    }

    #[test]
    fn only_a_run_takes_requests_to_open_a_url() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        driver.connect(OPENING, OPEN_PORT);
        assert!(driver.was_reset(OPENING));
        driver.say(
            OPENING,
            OPEN_PORT,
            &[ToHost::Open(b"https://a.example".to_vec())],
        );
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);
    }

    fn at(x: u16, y: u16) -> Point {
        Point { x, y }
    }

    /// A run on a machine with a desktop whose devices no driver has
    /// started, so the events wait in them.
    fn started_desktop<'a>(memory: &'a GuestMemory, input: &'a Input) -> Driver<'a> {
        let mut driver = Driver::new(memory, desktop(), Some(&run()), Some(input));
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        assert_eq!(driver.received(INIT), frames(&[run()]));
        driver
    }

    /// Asks for `request` on a connection of its own, and returns what the
    /// host sent back on it, and whether it then closed it.
    fn ask(driver: &mut Driver, port: u32, request: Computer) -> (Vec<u8>, bool) {
        driver.connect(port, COMPUTER_PORT);
        driver.say(port, COMPUTER_PORT, &[ToHost::Computer(request)]);
        (driver.received(port), driver.shut_down(port))
    }

    /// The whole answer to a request for a screenshot of `display`.
    fn screenshot_of(display: &Gpu) -> Vec<u8> {
        let png = display.screenshot();
        let mut parts: Vec<ToGuest> = (png.chunks(MAX_OUTPUT))
            .map(|part| ToGuest::Png(part.to_vec()))
            .collect();
        parts.push(ToGuest::Done);
        frames(&parts)
    }

    fn refusal(reason: &str) -> Vec<u8> {
        frames(&[ToGuest::Refused(reason.as_bytes().to_vec())])
    }

    #[test]
    fn the_arguments_say_whether_the_agent_may_call_an_agent() {
        for desktop in [false, true] {
            let (arguments, _) = kernel_arguments(&[], 0, true, desktop, true).unwrap();
            assert!(root::calls(&arguments), "{arguments}");
            let (arguments, _) = kernel_arguments(&[], 0, true, desktop, false).unwrap();
            assert!(!root::calls(&arguments), "{arguments}");
        }
    }

    #[test]
    fn a_run_reports_each_call_of_an_agent_and_sends_the_answer_that_it_gets() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        let mut frame = Vec::new();
        let call = Call::Start {
            agent: "helper".to_owned(),
            prompt: "Review it.".to_owned(),
        };
        ToHost::Call(call.clone()).write(&mut frame).unwrap();
        // A call that hasn't all come holds up no other.
        driver.connect(CALLING, CALL_PORT);
        driver.packet(CALLING, CALL_PORT, OP_RW, 0, &frame[..5]);
        assert_eq!(driver.seen(), []);
        driver.connect(MORE_CALLING, CALL_PORT);
        driver.say(MORE_CALLING, CALL_PORT, &[ToHost::Call(Call::List)]);
        assert_eq!(driver.seen(), [Seen::Call(1, Some(Call::List))]);
        driver.packet(CALLING, CALL_PORT, OP_RW, 0, &frame[5..]);
        assert_eq!(driver.seen(), [Seen::Call(2, Some(call))]);
        // Each answer goes to its own call, in the order that they come.
        let turn = frames(&[ToGuest::Turn {
            run: "helper1".to_owned(),
            stop: Some("end_turn".to_owned()),
        }]);
        input.answer_call(2, &turn);
        driver.woken();
        assert_eq!(driver.received(CALLING), turn);
        assert!(driver.shut_down(CALLING));
        assert_eq!(driver.received(MORE_CALLING), []);
        let listed = frames(&[ToGuest::Agent("helper".to_owned()), ToGuest::Done]);
        input.answer_call(1, &listed);
        driver.woken();
        assert_eq!(driver.received(MORE_CALLING), listed);
        assert!(driver.shut_down(MORE_CALLING));
        assert!(!driver.was_reset(CALLING) && !driver.was_reset(MORE_CALLING));
        assert_eq!(driver.seen(), []);
        assert!(!driver.shut_down(INIT));
    }

    #[test]
    fn a_call_that_the_guest_gives_up_on_is_reported_and_reset_and_gets_no_answer() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        driver.connect(CALLING, CALL_PORT);
        driver.say(CALLING, CALL_PORT, &[ToHost::Call(Call::List)]);
        assert_eq!(driver.seen(), [Seen::Call(1, Some(Call::List))]);
        driver.packet(CALLING, CALL_PORT, OP_SHUTDOWN, SHUTDOWN_BOTH, &[]);
        assert!(driver.was_reset(CALLING));
        assert_eq!(driver.seen(), [Seen::Call(1, None)]);
        input.answer_call(1, &frames(&[ToGuest::Done]));
        driver.woken();
        assert_eq!(driver.received(CALLING), []);
        // The next call has an id of its own.
        driver.connect(MORE_CALLING, CALL_PORT);
        driver.say(MORE_CALLING, CALL_PORT, &[ToHost::Call(Call::List)]);
        assert_eq!(driver.seen(), [Seen::Call(2, Some(Call::List))]);
        // An answer that comes as the guest gives up reaches no one either.
        input.answer_call(2, &frames(&[ToGuest::Done]));
        driver.packet(MORE_CALLING, CALL_PORT, OP_SHUTDOWN, SHUTDOWN_BOTH, &[]);
        assert!(driver.was_reset(MORE_CALLING));
        assert_eq!(driver.seen(), [Seen::Call(2, None)]);
        assert!(!driver.shut_down(INIT));
    }

    #[test]
    fn a_request_to_call_an_agent_that_isn_t_a_call_is_refused_as_malformed() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        driver.connect(CALLING, CALL_PORT);
        driver.say(
            CALLING,
            CALL_PORT,
            &[ToHost::Computer(Computer::Screenshot)],
        );
        assert_eq!(
            driver.received(CALLING),
            refusal("the request is malformed")
        );
        driver.connect(MORE_CALLING, CALL_PORT);
        let oversized = ((MAX_BODY + 1) as u32).to_le_bytes();
        driver.packet(MORE_CALLING, CALL_PORT, OP_RW, 0, &oversized);
        assert_eq!(
            driver.received(MORE_CALLING),
            refusal("the request is malformed")
        );
        assert_eq!(driver.seen(), []);
        assert!(!driver.shut_down(INIT));
    }

    #[test]
    fn a_call_before_the_harness_runs_or_after_or_on_a_machine_that_isn_t_a_run_is_reset() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), Some(&input));
        driver.connect(INIT, PORT);
        driver.connect(CALLING, CALL_PORT);
        driver.say(CALLING, CALL_PORT, &[ToHost::Call(Call::List)]);
        assert!(driver.was_reset(CALLING));
        driver.say(INIT, PORT, &[ready()]);
        driver.say(INIT, PORT, &[ToHost::Exited(0)]);
        driver.connect(MORE_CALLING, CALL_PORT);
        driver.say(MORE_CALLING, CALL_PORT, &[ToHost::Call(Call::List)]);
        assert!(driver.was_reset(MORE_CALLING));
        assert_eq!(driver.seen(), [Seen::Ready("6.1.0".to_owned())]);

        let memory = self::memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        driver.connect(CALLING, CALL_PORT);
        assert!(driver.was_reset(CALLING));
    }

    #[test]
    fn a_run_without_a_desktop_refuses_each_computer_use_request() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started(&memory, &input);
        driver.seen();
        let answer = ask(&mut driver, COMPUTING, Computer::Screenshot);
        assert_eq!(answer, (refusal("this machine has no desktop"), true));
        let answer = ask(&mut driver, MORE_COMPUTING, Computer::PointerMove(at(1, 1)));
        assert_eq!(answer, (refusal("this machine has no desktop"), true));
        assert_eq!(driver.seen(), []);
        assert!(!driver.shut_down(INIT));
    }

    // spec(OS): `screenshot`, `capture`, `windows`, and `ui_tree` don't wait, and return what is there.
    #[test]
    fn a_screenshot_is_the_screen_s_png_in_parts_then_done() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        let answer = ask(&mut driver, COMPUTING, Computer::Screenshot);
        assert_eq!(answer, (screenshot_of(&Gpu::new()), true));
        assert_eq!(driver.alarm(), None);
    }

    #[test]
    fn a_tool_is_done_once_its_events_wait_in_their_device_and_the_screen_settles() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        let sent = driver.now();
        let answer = ask(&mut driver, COMPUTING, Computer::PointerMove(at(1279, 799)));
        assert_eq!(answer, (Vec::new(), false));
        assert_eq!(driver.alarm(), Some(sent + QUIET));
        // Waking early changes nothing.
        driver.hands.now.set(sent + QUIET - Duration::from_nanos(1));
        driver.woken();
        assert_eq!(driver.received(COMPUTING), []);
        assert_eq!(driver.alarm(), Some(sent + QUIET));
        driver.ring();
        assert_eq!(driver.received(COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(COMPUTING));
        let answer = ask(
            &mut driver,
            MORE_COMPUTING,
            Computer::PointerMove(at(1280, 799)),
        );
        let outside = refusal("(1280, 799) is outside the 1280 by 800 screen");
        assert_eq!(answer, (outside, true));
    }

    /// The init asks for an app's click on a connection of its own, so the
    /// host goes on with it when the app hangs up, and releases the button.
    // spec(ap mcp): A pixel-level call that is cancelled before its turn does nothing, and one that has started goes on to its end, so no key or button stays pressed.
    #[test]
    fn a_click_that_its_app_cancels_is_carried_out_to_its_end() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        let click = Computer::Click {
            at: at(1, 1),
            button: Button::Left,
            count: 1,
        };
        driver.connect(1023, TOOL_PORT);
        let tool = ToGuest::Tool(Tool::Host(click.clone()));
        input.send_exec(7, &tool).unwrap();
        driver.woken();
        assert_eq!(driver.received(1023), frames(&[tool]));
        let answer = ask(&mut driver, COMPUTING, click);
        assert_eq!(answer, (Vec::new(), false));
        input.exec_hung_up(7);
        driver.woken();
        assert!(driver.was_reset(1023));
        assert!(!driver.was_reset(COMPUTING));
        driver.ring();
        assert_eq!(driver.received(COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(COMPUTING));
    }

    #[test]
    fn a_lock_s_key_goes_to_its_device_with_the_locks_it_leaves() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        input.send_events(Kind::Keyboard, &[pressed(KEY_B, 1)]);
        input.select_layout(0, 16).unwrap();
        // The guest writes to the vsock device before the host is woken.
        driver.connect(COMPUTING, COMPUTER_PORT);
        let locks = ToGuest::Layout {
            index: 0,
            locked: 16,
        };
        assert_eq!(driver.received(INIT), frames(&[locks]));
        assert_eq!(input.events.lock().unwrap().room_taken(), 0);
    }

    /// Fills the keyboard's queue with a window's keys, which its driver,
    /// not started yet, leaves there.
    fn fill_keyboard(input: &Input, driver: &mut Driver) {
        // Each press and each release is a report of two events.
        for value in [1, 0].repeat(MAX_QUEUED / 4) {
            input.send_events(Kind::Keyboard, &[pressed(KEY_B, value)]);
            driver.woken();
        }
    }

    #[test]
    fn a_tool_waits_for_room_in_its_device_and_holds_back_the_next() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        fill_keyboard(&input, &mut driver);
        let answer = ask(&mut driver, COMPUTING, Computer::Type("a".to_owned()));
        assert_eq!(answer, (Vec::new(), false));
        let answer = ask(&mut driver, MORE_COMPUTING, Computer::Screenshot);
        assert_eq!(answer, (Vec::new(), false));
        assert!(!driver.was_reset(MORE_COMPUTING));
        // The keyboard's driver starts, with room for every event.
        let table = 0x40_0000;
        driver.start_in(3, 0, table);
        let mut taken = 0;
        while driver.alarm().is_none() && taken < 64 {
            // Each round comes a while after the last.
            driver
                .hands
                .now
                .set(driver.now() + Duration::from_millis(1));
            driver.offer_events(3, table, taken);
            taken += 1;
            driver.collect();
        }
        assert_eq!(driver.received(COMPUTING), [], "after {taken} rounds");
        // The quiet time starts once the last report is in its device.
        assert_eq!(driver.alarm(), Some(driver.now() + QUIET));
        driver.ring();
        assert_eq!(driver.received(COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(COMPUTING));
        let screenshot = driver.received(MORE_COMPUTING);
        assert!(screenshot.ends_with(&frames(&[ToGuest::Done])));
        assert!(driver.shut_down(MORE_COMPUTING));
    }

    #[test]
    fn a_guest_that_resets_its_vsock_device_leaves_no_computer_use_requests_behind() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        fill_keyboard(&input, &mut driver);
        ask(&mut driver, COMPUTING, Computer::Type("a".to_owned()));
        for round in 0..4 {
            driver.reset_vsock();
            driver.connect_all(COMPUTER_PORT);
            assert_eq!(driver.machine.waiting.len(), VSOCK_CONNECTIONS, "{round}");
        }
        // The text still waits for room in the keyboard.
        let computing = &driver.machine.computing;
        assert!(matches!(computing, Some((_, Computing::Pressing(_)))));
    }

    #[test]
    fn a_tool_that_waits_for_room_goes_before_a_window_s_keys() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        fill_keyboard(&input, &mut driver);
        let answer = ask(&mut driver, COMPUTING, Computer::Type("a".to_owned()));
        assert_eq!(answer, (Vec::new(), false));
        input.send_events(Kind::Keyboard, &[pressed(KEY_B, 1)]);
        driver.woken();
        let events = driver.take_events(KEYBOARD);
        let end = [pressed(KEY_A, 0), REPORT, pressed(KEY_B, 1), REPORT];
        assert_eq!(events.last_chunk(), Some(&end));
    }

    // spec(OS): While Caps Lock is on, the compositor types every text, so each letter keeps the case it was given, and Caps Lock stays on.
    // spec(OS): `key` presses the same keys whether Caps Lock is on or off, as a person does, so while it is on, a letter that `key` presses comes in the other case.
    #[test]
    fn the_host_leaves_a_text_to_the_compositor_while_the_caps_lock_led_is_on() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        driver.light_caps_lock(true, 0);
        let answer = ask(&mut driver, COMPUTING, Computer::Type("b".to_owned()));
        assert_eq!(answer, (frames(&[ToGuest::NoKey]), true));
        let answer = ask(&mut driver, MORE_COMPUTING, Computer::Key("b".to_owned()));
        assert_eq!(answer, (Vec::new(), false));
        driver.ring();
        assert!(driver.shut_down(MORE_COMPUTING));
        driver.light_caps_lock(false, 1);
        let answer = ask(&mut driver, CALLING, Computer::Type("a".to_owned()));
        assert_eq!(answer, (Vec::new(), false));
        let keys = [KEY_B, KEY_A].map(|code| [pressed(code, 1), REPORT, pressed(code, 0), REPORT]);
        assert_eq!(driver.take_events(KEYBOARD), keys.concat());
    }

    #[test]
    fn a_computer_use_request_that_isn_t_one_is_refused() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        driver.connect(COMPUTING, COMPUTER_PORT);
        driver.say(COMPUTING, COMPUTER_PORT, &[ToHost::Stdout(b"x".to_vec())]);
        assert_eq!(
            driver.received(COMPUTING),
            refusal("the request is malformed")
        );
        assert!(driver.shut_down(COMPUTING));
        driver.connect(MORE_COMPUTING, COMPUTER_PORT);
        let oversized = ((MAX_BODY + 1) as u32).to_le_bytes();
        driver.packet(MORE_COMPUTING, COMPUTER_PORT, OP_RW, 0, &oversized);
        let answer = driver.received(MORE_COMPUTING);
        assert_eq!(answer, refusal("the request is malformed"));
        assert!(!driver.shut_down(INIT));
    }

    // spec(OS): The pixel-level tools run one at a time, so a call that comes while another runs waits for it to return.
    #[test]
    fn a_computer_use_request_waits_for_the_one_before_it() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        let mut frame = Vec::new();
        ToHost::Computer(Computer::Screenshot)
            .write(&mut frame)
            .unwrap();
        driver.connect(COMPUTING, COMPUTER_PORT);
        driver.packet(COMPUTING, COMPUTER_PORT, OP_RW, 0, &frame[..3]);
        // The next one comes whole, and waits.
        let answer = ask(&mut driver, MORE_COMPUTING, Computer::PointerMove(at(1, 1)));
        assert_eq!(answer, (Vec::new(), false));
        assert!(!driver.was_reset(MORE_COMPUTING));
        assert_eq!(driver.received(COMPUTING), []);
        driver.packet(COMPUTING, COMPUTER_PORT, OP_RW, 0, &frame[3..]);
        assert!(
            driver
                .received(COMPUTING)
                .ends_with(&frames(&[ToGuest::Done]))
        );
        assert!(driver.shut_down(COMPUTING));
        assert_eq!(driver.received(MORE_COMPUTING), []);
        driver.ring();
        assert_eq!(driver.received(MORE_COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(MORE_COMPUTING));
    }

    // spec(OS): A program in the guest that starts to ask for a pixel-level tool, and hasn't finished asking 5 seconds later, gets no answer, so it holds up the calls after it for 5 seconds at most.
    #[test]
    fn a_computer_use_request_that_never_finishes_arriving_is_reset_at_the_limit() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        let started = driver.now();
        let mut frame = Vec::new();
        ToHost::Computer(Computer::Screenshot)
            .write(&mut frame)
            .unwrap();
        // Two requests stop part of the way, and a whole one comes after.
        for port in [COMPUTING, MORE_COMPUTING] {
            driver.connect(port, COMPUTER_PORT);
            driver.packet(port, COMPUTER_PORT, OP_RW, 0, &frame[..3]);
        }
        let answer = ask(&mut driver, LAST_COMPUTING, Computer::PointerMove(at(1, 1)));
        assert_eq!(answer, (Vec::new(), false));
        assert_eq!(driver.alarm(), Some(started + ARRIVAL));
        // Waking early changes nothing.
        driver
            .hands
            .now
            .set(started + ARRIVAL - Duration::from_nanos(1));
        driver.woken();
        assert!(!driver.was_reset(COMPUTING));
        // Both partial requests started together, so they end together.
        driver.ring();
        for port in [COMPUTING, MORE_COMPUTING] {
            assert!(driver.was_reset(port));
            assert_eq!(driver.received(port), []);
        }
        // The whole one waited past its own limit, and is carried out.
        assert_eq!(driver.alarm(), Some(started + ARRIVAL + QUIET));
        driver.ring();
        assert_eq!(driver.received(LAST_COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(LAST_COMPUTING));
    }

    // spec(OS): A program in the guest that hasn't read all of a pixel-level tool's answer 5 seconds after the host starts to send it may lose the rest, so an unread answer holds up the calls after it for 5 seconds at most.
    #[test]
    fn a_computer_use_answer_that_the_guest_stops_taking_is_reset_at_the_limit() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = started_desktop(&memory, &input);
        driver.draw_noise();
        let started = driver.now();
        // Two programs ask for a screenshot, and stop reading part of the
        // way. A third asks for a tool after them.
        for port in [COMPUTING, MORE_COMPUTING] {
            let request = [ToHost::Computer(Computer::Screenshot)];
            driver.connect(port, COMPUTER_PORT);
            driver.say(port, COMPUTER_PORT, &request);
        }
        let answer = ask(&mut driver, LAST_COMPUTING, Computer::PointerMove(at(1, 1)));
        assert_eq!(answer, (Vec::new(), false));
        let room = driver.room;
        let mut taken = driver.received(COMPUTING);
        assert_eq!(taken.len(), room as usize);
        assert_eq!(driver.received(MORE_COMPUTING), []);
        assert_eq!(DELIVERY, Duration::from_secs(5));
        assert_eq!(driver.alarm(), Some(started + DELIVERY));
        // Waking early changes nothing, and the first program reads on just
        // in time, so it gets its whole answer.
        let late = started + DELIVERY - Duration::from_nanos(1);
        driver.hands.now.set(late);
        driver.woken();
        driver.room = 4 << 20;
        driver.packet(COMPUTING, COMPUTER_PORT, OP_CREDIT_UPDATE, 0, &[]);
        driver.room = room;
        taken.extend(driver.received(COMPUTING));
        let (display, _) = driver.machine.display.as_ref().unwrap();
        // Not `assert_eq`, which would print megabytes.
        assert!(taken == screenshot_of(display));
        assert!(driver.shut_down(COMPUTING));
        assert!(!driver.was_reset(COMPUTING));
        // The second one's time starts once its answer does, and runs out.
        assert_eq!(driver.received(MORE_COMPUTING).len(), room as usize);
        assert_eq!(driver.alarm(), Some(late + DELIVERY));
        driver.ring();
        assert!(driver.was_reset(MORE_COMPUTING));
        assert_eq!(driver.received(MORE_COMPUTING), []);
        // The third is carried out.
        assert_eq!(driver.alarm(), Some(late + DELIVERY + QUIET));
        driver.ring();
        assert_eq!(driver.received(LAST_COMPUTING), frames(&[ToGuest::Done]));
        assert!(driver.shut_down(LAST_COMPUTING));
    }

    #[test]
    fn a_computer_use_request_before_the_harness_runs_or_after_is_reset() {
        let memory = memory();
        let input = Input::new([-1, -1]);
        let mut driver = Driver::new(&memory, desktop(), Some(&run()), Some(&input));
        driver.connect(INIT, PORT);
        driver.connect(COMPUTING, COMPUTER_PORT);
        assert!(driver.was_reset(COMPUTING));
        driver.say(INIT, PORT, &[ready()]);
        driver.say(INIT, PORT, &[ToHost::Exited(0)]);
        driver.connect(MORE_COMPUTING, COMPUTER_PORT);
        driver.say(
            MORE_COMPUTING,
            COMPUTER_PORT,
            &[ToHost::Computer(Computer::Screenshot)],
        );
        assert!(driver.was_reset(MORE_COMPUTING));
        assert_eq!(driver.received(MORE_COMPUTING), []);
    }

    #[test]
    fn a_machine_without_a_run_or_a_desktop_takes_no_computer_use_request() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), Some(&run()), None);
        driver.connect(INIT, PORT);
        driver.say(INIT, PORT, &[ready()]);
        driver.connect(COMPUTING, COMPUTER_PORT);
        assert!(driver.was_reset(COMPUTING));
    }

    // spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
    #[test]
    fn each_tool_s_reports_go_to_its_device_in_order() {
        let pointer = |events: &[(u16, u16, i32)]| {
            let events = events.iter().map(|(kind, code, value)| InputEvent {
                kind: *kind,
                code: *code,
                value: *value,
            });
            (Kind::Pointer, events.collect::<Vec<_>>())
        };
        let moved = |x, y| pointer(&[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)]);
        for count in 1..=3 {
            let click = Computer::Click {
                at: at(3, 4),
                button: Button::Middle,
                count,
            };
            let mut expected = vec![moved(3, 4)];
            for _ in 0..count {
                expected.push(pointer(&[(EV_KEY, BTN_MIDDLE, 1)]));
                expected.push(pointer(&[(EV_KEY, BTN_MIDDLE, 0)]));
            }
            assert_eq!(
                computer_reports(&click, &Layout::default()).unwrap(),
                expected
            );
        }
        let still = Computer::Scroll {
            at: at(0, 0),
            dx: 0,
            dy: 0,
        };
        assert_eq!(
            computer_reports(&still, &Layout::default()).unwrap(),
            [moved(0, 0)]
        );
        let scroll = Computer::Scroll {
            at: at(0, 0),
            dx: i16::MIN,
            dy: i16::MIN,
        };
        let turned = pointer(&[(EV_REL, REL_HWHEEL, -32768), (EV_REL, REL_WHEEL, 32768)]);
        assert_eq!(
            computer_reports(&scroll, &Layout::default()).unwrap(),
            [moved(0, 0), turned]
        );
        let typed = computer_reports(&Computer::Type("a".to_owned()), &Layout::default()).unwrap();
        let key = |value| {
            let event = InputEvent {
                kind: EV_KEY,
                code: 30,
                value,
            };
            (Kind::Keyboard, vec![event])
        };
        assert_eq!(typed, [key(1), key(0)]);
    }

    // spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
    // spec(OS): The compositor also types a text that would take more than 15 key presses, counting each press of Shift or AltGr, because the guest can lose virtual keys that come faster than the compositor reads them.
    #[test]
    fn computer_use_types_in_the_layout_of_your_keymap() {
        let input = Input::new([-1, -1]);
        let typed = |text: &str| {
            let request = Computer::Type(text.to_owned());
            let reports = computer_reports(&request, &input.layout())?;
            Ok::<Vec<_>, Unfit>(reports.into_iter().flat_map(|(_, events)| events).collect())
        };
        assert_eq!(*input.layout(), Layout::default());
        // The compositor types a text of more presses than the guest is sure
        // to keep, Shift's too.
        assert_eq!(typed("AAAAAAAa").map(|events| events.len()), Ok(30));
        assert_eq!(typed("AAAAAAAA"), Err(Unfit::NoKey));
        // A keymap whose only key, A on a US keyboard, gives q.
        let keymap = "xkb_keymap { xkb_keycodes { <AC01> = 38; }; \
            xkb_symbols { key <AC01> { [ 0x71 ] }; }; };";
        input.keymap(keymap.as_bytes()).unwrap();
        let pressed = |value| InputEvent {
            kind: EV_KEY,
            code: 30,
            value,
        };
        assert_eq!(typed("q"), Ok(vec![pressed(1), pressed(0)]));
        assert_eq!(typed("a"), Err(Unfit::NoKey));
        assert_eq!(
            typed(&"q".repeat(15)),
            Ok([pressed(1), pressed(0)].repeat(15))
        );
        assert_eq!(typed(&"q".repeat(16)), Err(Unfit::NoKey));
        // A keymap too large to send changes nothing.
        assert!(input.keymap(&vec![b' '; MAX_KEYMAP + 1]).is_err());
        assert_eq!(typed("q"), Ok(vec![pressed(1), pressed(0)]));
        // One with no key that `ap` can read, or none, gives the default.
        for keymap in [&b"\xff"[..], b"xkb_keymap { };", b""] {
            input.keymap(keymap).unwrap();
            assert_eq!(*input.layout(), Layout::default(), "{keymap:?}");
        }
        // Of a keymap of two layouts, where that key gives q and then a,
        // the one you select, which the same keymap leaves selected, and
        // which starts at the first again with another.
        let keymap = "xkb_keymap { xkb_keycodes { <AC01> = 38; }; xkb_symbols { \
            key <AC01> { symbols[1]= [ 0x71 ], symbols[2]= [ 0x61 ] }; }; };";
        input.keymap(keymap.as_bytes()).unwrap();
        assert_eq!(typed("q"), Ok(vec![pressed(1), pressed(0)]));
        input.select_layout(1, 0).unwrap();
        assert_eq!(typed("a"), Ok(vec![pressed(1), pressed(0)]));
        input.keymap(keymap.as_bytes()).unwrap();
        assert_eq!(typed("a"), Ok(vec![pressed(1), pressed(0)]));
        input.keymap(format!("{keymap} ").as_bytes()).unwrap();
        assert_eq!(typed("q"), Ok(vec![pressed(1), pressed(0)]));
        // With no keymap that `ap` can read, it stays the default.
        input.keymap(b"").unwrap();
        input.select_layout(1, 0).unwrap();
        assert_eq!(*input.layout(), Layout::default());
    }

    // spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
    #[test]
    fn a_tool_with_a_point_outside_the_screen_or_a_bad_count_does_nothing() {
        let outside = [at(1280, 0), at(0, 800), at(u16::MAX, u16::MAX)];
        for point in outside {
            let reason = format!(
                "({}, {}) is outside the 1280 by 800 screen",
                point.x, point.y
            );
            for request in [
                Computer::PointerMove(point),
                Computer::Click {
                    at: point,
                    button: Button::Left,
                    count: 1,
                },
                Computer::Drag {
                    from: at(0, 0),
                    to: point,
                },
                Computer::Drag {
                    from: point,
                    to: at(0, 0),
                },
                Computer::Scroll {
                    at: point,
                    dx: 1,
                    dy: 1,
                },
            ] {
                assert_eq!(
                    computer_reports(&request, &Layout::default()),
                    Err(reason.clone().into()),
                    "{request:?}"
                );
            }
        }
        for count in [0, 4, u8::MAX] {
            let click = Computer::Click {
                at: at(0, 0),
                button: Button::Left,
                count,
            };
            let reason = format!("a click's count is 1, 2, or 3, not {count}");
            assert_eq!(
                computer_reports(&click, &Layout::default()),
                Err(reason.into())
            );
        }
    }

    #[test]
    fn connecting_to_memory_port_grows_virtio_mem_once_and_pulses_its_line() {
        const MEM_SLOT: u64 = 1;
        const MEM_LINE: u32 = LINE + 1;
        const REQUESTED_SIZE: u64 = 0x100 + 48;
        let memory = memory();
        let region = (DESKTOP_MEMORY - MEMORY) as u64;
        let parts = Parts {
            mem: Some(Mem::new(MEMORY as u64, region)),
            ..no_parts()
        };
        let mut driver = Driver::new(&memory, parts, None, None);
        assert_eq!(driver.get_in(MEM_SLOT, DEVICE_ID), 24);
        assert_eq!(driver.get_in(MEM_SLOT, REQUESTED_SIZE), 0);
        driver.set_in(MEM_SLOT, STATUS, DRIVER_OK);

        driver.connect(5011, MEMORY_PORT);
        assert!(driver.shut_down(5011));
        assert!(!driver.was_reset(5011));
        let low = u64::from(driver.get_in(MEM_SLOT, REQUESTED_SIZE));
        let high = u64::from(driver.get_in(MEM_SLOT, REQUESTED_SIZE + 4));
        assert_eq!(low | (high << 32), region);
        let mem_pulses = |driver: &Driver| {
            driver
                .pulses
                .borrow()
                .iter()
                .filter(|line| **line == MEM_LINE)
                .count()
        };
        assert_eq!(mem_pulses(&driver), 1);

        // A second connection changes nothing and doesn't pulse again.
        driver.connect(5012, MEMORY_PORT);
        assert!(driver.shut_down(5012));
        assert!(!driver.was_reset(5012));
        assert_eq!(mem_pulses(&driver), 1);
    }

    #[test]
    fn without_virtio_mem_connecting_to_memory_port_is_reset() {
        let memory = memory();
        let mut driver = Driver::new(&memory, no_parts(), None, None);
        driver.connect(5011, MEMORY_PORT);
        assert!(driver.was_reset(5011));
    }
}
