//! The virtio-gpu device, in its 2D mode: one scanout of 1280 by 800 pixels,
//! which the guest's kernel drives as a DRM device. It offers no 3D, no EDID,
//! and no blobs, and needs no GPU on the host.
//!
//! The guest draws into resources, which are images the device holds. Each
//! is copied from the guest memory that the guest attached as its backing,
//! when the guest transfers it. A flush of the resource on the scanout copies
//! it into the device's own copy of the screen, which is what screenshots
//! read. Nothing else writes that copy.
//!
//! Every command comes from the guest, so nothing in it is trusted. A command
//! the device can't serve gets an error, and the resources it holds are
//! bounded in count and in bytes.
//!
//! A window in another process can show the screen, through [`Shared`]: a
//! memory file that each flush writes too, and a stream on which the device
//! says which part of the screen the flush changed, one [`DAMAGE`] message a
//! rectangle.
//!
//! The compositor flushes only what it drew anew, so a flush is how the VMM
//! knows the screen changed. [`Settling`] waits for it to stop.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::time::{Duration, Instant};

use crate::memory::GuestMemory;
use crate::sys::Mapping;
use crate::virtio::{Chain, Transport};

/// The width of the screen, in pixels.
pub const WIDTH: u32 = 1280;
/// The height of the screen, in pixels.
pub const HEIGHT: u32 = 800;

/// The bytes of the screen in a [`Shared`] file: `WIDTH` by `HEIGHT`
/// pixels, row by row from the top left, each four bytes of blue, green,
/// red, and zero, which Wayland calls `xrgb8888`.
pub const SHARED_BYTES: usize = (WIDTH * HEIGHT * 4) as usize;
/// Optional shared-memory mailbox page appended after [`SHARED_BYTES`] for
/// bounded, untrusted compositor motion hints.
pub const SHARED_HINTS_BYTES: usize = 4096;
/// Maximum number of untrusted motion hints carried per flush.
pub const MAX_MOTION_HINTS: usize = 16;
/// Wire header bytes for a guest-to-VMM motion hint transfer (`APMHINT1`,
/// count, reserved).
pub const MOTION_HINT_HEADER: usize = 16;
/// Wire bytes for one [`MotionHint`] (`x, y, width, height, dx, dy`).
pub const MOTION_HINT_SIZE: usize = 24;
/// Bytes of the guest hint transfer buffer (`100 x 1` 32-bit pixels = 400 B).
pub const MOTION_HINT_BUFFER_BYTES: usize =
    MOTION_HINT_HEADER + MAX_MOTION_HINTS * MOTION_HINT_SIZE;
const MOTION_HINT_MAGIC: [u8; 8] = *b"APMHINT1";
/// Number of `u32` words per hint in the shared mailbox (`x, y, w, h, dx, dy`).
const SHARED_HINT_WORDS: usize = 6;
/// The bytes of a message that says which part of the screen changed: the
/// rectangle's left, top, width, and height, each a little-endian `u32`.
pub const DAMAGE: usize = 16;

/// A bounded, untrusted optimization hint from the guest compositor saying
/// that pixels in destination rectangle `(x, y, width, height)` moved by
/// `(dx, dy)` pixels from the previous frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionHint {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub dx: i32,
    pub dy: i32,
}

/// Strictly validates an untrusted [`MotionHint`] against the screen bounds.
pub fn validate_motion_hint(hint: MotionHint) -> Option<MotionHint> {
    if hint.width == 0 || hint.height == 0 || (hint.dx == 0 && hint.dy == 0) {
        return None;
    }
    if hint.dx == i32::MIN || hint.dy == i32::MIN {
        return None;
    }
    let right = hint.x.checked_add(hint.width)?;
    let bottom = hint.y.checked_add(hint.height)?;
    if right > WIDTH || bottom > HEIGHT {
        return None;
    }
    if hint.dx.abs() >= WIDTH as i32 || hint.dy.abs() >= HEIGHT as i32 {
        return None;
    }
    // At least part of the shifted source rectangle must lie on the screen.
    let sx0 = (i64::from(hint.x) - i64::from(hint.dx)).max(0);
    let sy0 = (i64::from(hint.y) - i64::from(hint.dy)).max(0);
    let sx1 = (i64::from(right) - i64::from(hint.dx)).min(i64::from(WIDTH));
    let sy1 = (i64::from(bottom) - i64::from(hint.dy)).min(i64::from(HEIGHT));
    if sx0 >= sx1 || sy0 >= sy1 {
        return None;
    }
    Some(hint)
}

/// Packs a [`MotionHint`] into its 6 wire `u32` words (`x, y, width, height, dx, dy`).
const fn hint_words(hint: MotionHint) -> [u32; SHARED_HINT_WORDS] {
    [
        hint.x,
        hint.y,
        hint.width,
        hint.height,
        hint.dx as u32,
        hint.dy as u32,
    ]
}

/// Encodes up to [`MAX_MOTION_HINTS`] hints into `out` (at least
/// [`MOTION_HINT_BUFFER_BYTES`] bytes) for transfer over a 2D virtio-gpu buffer.
pub fn encode_motion_hints(hints: &[MotionHint], out: &mut [u8]) {
    if out.len() < MOTION_HINT_HEADER {
        return;
    }
    let max_fit = ((out.len() - MOTION_HINT_HEADER) / MOTION_HINT_SIZE).min(MAX_MOTION_HINTS);
    let mut written = 0usize;
    for &hint in hints {
        if written >= max_fit {
            break;
        }
        let Some(hint) = validate_motion_hint(hint) else {
            continue;
        };
        let off = MOTION_HINT_HEADER + written * MOTION_HINT_SIZE;
        for (i, field) in hint_words(hint).into_iter().enumerate() {
            out[off + i * 4..off + i * 4 + 4].copy_from_slice(&field.to_le_bytes());
        }
        written += 1;
    }
    out[..8].copy_from_slice(&MOTION_HINT_MAGIC);
    out[8..12].copy_from_slice(&(written as u32).to_le_bytes());
    out[12..16].copy_from_slice(&0_u32.to_le_bytes());
}

/// Decodes and strictly validates a guest hint buffer. Returns `None` if the
/// buffer does not carry the hint header magic or has malformed framing.
pub fn decode_motion_hints(bytes: &[u8]) -> Option<Vec<MotionHint>> {
    if bytes.len() < MOTION_HINT_HEADER || bytes[..8] != MOTION_HINT_MAGIC {
        return None;
    }
    let count = u32_at(bytes, 8) as usize;
    let reserved = u32_at(bytes, 12);
    if reserved != 0 || count > MAX_MOTION_HINTS {
        return None;
    }
    let needed = MOTION_HINT_HEADER.checked_add(count.checked_mul(MOTION_HINT_SIZE)?)?;
    if bytes.len() < needed {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let off = MOTION_HINT_HEADER + idx * MOTION_HINT_SIZE;
        let hint = MotionHint {
            x: u32_at(bytes, off),
            y: u32_at(bytes, off + 4),
            width: u32_at(bytes, off + 8),
            height: u32_at(bytes, off + 12),
            dx: u32_at(bytes, off + 16) as i32,
            dy: u32_at(bytes, off + 20) as i32,
        };
        if let Some(valid) = validate_motion_hint(hint) {
            out.push(valid);
        }
    }
    Some(out)
}

/// Serializes `hints` into a [`SHARED_HINTS_BYTES`] mailbox snapshot at even
/// seqlock sequence `seq` (used by tests simulating the VMM side).
pub fn shared_hints_page(seq: u32, hints: &[MotionHint]) -> [u8; SHARED_HINTS_BYTES] {
    let mut page = [0u8; SHARED_HINTS_BYTES];
    let even_seq = seq & !1;
    let mut count = 0usize;
    for &hint in hints {
        if count >= MAX_MOTION_HINTS {
            break;
        }
        let Some(hint) = validate_motion_hint(hint) else {
            continue;
        };
        let off = 8 + count * SHARED_HINT_WORDS * 4;
        for (i, word) in hint_words(hint).into_iter().enumerate() {
            page[off + i * 4..off + i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        count += 1;
    }
    page[..4].copy_from_slice(&even_seq.to_le_bytes());
    page[4..8].copy_from_slice(&(count as u32).to_le_bytes());
    page
}

/// Reads the latest bounded motion hints from a 4-byte-aligned shared mailbox
/// page (`SHARED_HINTS_BYTES` bytes) using a lock-free atomic seqlock.
/// Returns `None` if the writer is active, torn, or no new sequence arrived.
pub fn read_shared_hints(page: &[u8], last_seq: &mut u32) -> Option<Vec<MotionHint>> {
    if page.len() < SHARED_HINTS_BYTES || !page.as_ptr().cast::<AtomicU32>().is_aligned() {
        return None;
    }
    // SAFETY: `page` is at least `SHARED_HINTS_BYTES` bytes long and 4-byte
    // aligned; `AtomicU32` has the same size and alignment as `u32`, and the
    // VMM writes the same words atomically.
    let words = unsafe {
        std::slice::from_raw_parts(page.as_ptr().cast::<AtomicU32>(), SHARED_HINTS_BYTES / 4)
    };
    // Rust restricts atomic loads on `PROT_READ` memory to `Relaxed`, paired
    // with an acquire fence to establish seqlock ordering.
    let s1 = words[0].load(Ordering::Relaxed);
    fence(Ordering::Acquire);
    if s1 & 1 != 0 || s1 == *last_seq {
        return None;
    }
    let count = (words[1].load(Ordering::Relaxed) as usize).min(MAX_MOTION_HINTS);
    let mut raw = [MotionHint {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
        dx: 0,
        dy: 0,
    }; MAX_MOTION_HINTS];
    for (idx, slot) in raw[..count].iter_mut().enumerate() {
        let base = 2 + idx * SHARED_HINT_WORDS;
        *slot = MotionHint {
            x: words[base].load(Ordering::Relaxed),
            y: words[base + 1].load(Ordering::Relaxed),
            width: words[base + 2].load(Ordering::Relaxed),
            height: words[base + 3].load(Ordering::Relaxed),
            dx: words[base + 4].load(Ordering::Relaxed) as i32,
            dy: words[base + 5].load(Ordering::Relaxed) as i32,
        };
    }
    fence(Ordering::Acquire);
    let s2 = words[0].load(Ordering::Relaxed);
    if s1 != s2 {
        return None;
    }
    *last_seq = s1;
    let valid = raw[..count]
        .iter()
        .copied()
        .filter_map(validate_motion_hint)
        .collect();
    Some(valid)
}
/// How long the screen must go without a flush to have settled.
pub const QUIET: Duration = Duration::from_millis(250);
/// How long after an action's last input the screen has to settle.
pub const LIMIT: Duration = Duration::from_secs(3);

const DEVICE_ID: u32 = 16;
const QUEUE_SIZE: u16 = 256;
const CONTROL: usize = 0;
/// The driver moves its cursor on a queue of its own. The device draws no
/// cursor, so it hands those chains back untouched.
const QUEUES: usize = 2;
const STATUS: u64 = 0x070;

/// The most resources the guest may hold at once.
const MAX_RESOURCES: usize = 64;
/// The most bytes all resources may hold at once: sixteen screens.
const MAX_BYTES: u64 = 64 << 20;
/// The most pieces of guest memory all backings may have at once. A screen
/// whose every page lies apart needs 1000.
const MAX_PIECES: usize = 1 << 16;
const BYTES_PER_PIXEL: u32 = 4;

const HEADER: usize = 24;
const FLAG_FENCE: u32 = 1;
const PIECE: usize = 16;
const MODES: usize = 16;
const MODE: usize = 24;

const GET_DISPLAY_INFO: u32 = 0x0100;
const RESOURCE_CREATE_2D: u32 = 0x0101;
const RESOURCE_UNREF: u32 = 0x0102;
const SET_SCANOUT: u32 = 0x0103;
const RESOURCE_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const RESOURCE_DETACH_BACKING: u32 = 0x0107;

const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const ERR_INVALID_PARAMETER: u32 = 0x1205;

/// A virtio-gpu device with one scanout, and the VMM's copy of its screen.
pub struct Gpu {
    transport: Transport,
    resources: BTreeMap<u32, Resource>,
    /// The bytes that all resources hold.
    bytes: u64,
    /// The pieces that all backings have.
    pieces: usize,
    scanout: Option<Scanout>,
    screen: Option<Box<[u8]>>,
    shared: Option<Shared>,
    /// Bounded, untrusted motion hints received for the next scanout flush.
    pending_hints: Vec<MotionHint>,
    /// How many flushes have reached the screen.
    drawn: u64,
}

/// A wait for the screen to settle after an action's last input. It has
/// settled once it goes [`QUIET`] without a flush, unless [`LIMIT`] passes
/// first. The caller says what time it is, each time.
#[derive(Clone, Copy, Debug)]
pub struct Settling {
    /// When the limit passes.
    limit: Instant,
    /// When the action's last input was sent, or the last flush since.
    last: Instant,
    /// Whether a quiet time has passed already.
    settled: bool,
}

/// Where a [`Settling`] wait stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    /// The screen settled.
    Settled,
    /// The limit passed before the screen settled.
    Unsettled,
    /// Nothing is known before this time, unless a flush comes first.
    Until(Instant),
}

impl Settling {
    /// A wait that starts at `input`, when the action's last input was sent.
    pub fn after(input: Instant) -> Self {
        Self {
            limit: input + LIMIT,
            last: input,
            settled: false,
        }
    }

    /// The screen was flushed at `now`.
    pub fn drawn(&mut self, now: Instant) {
        self.settled |= self.quiet_by(now);
        self.last = self.last.max(now);
    }

    /// Where the wait stands at `now`.
    pub fn at(&self, now: Instant) -> Settle {
        if self.settled || self.quiet_by(now) {
            Settle::Settled
        } else if now >= self.limit {
            Settle::Unsettled
        } else {
            Settle::Until((self.last + QUIET).min(self.limit))
        }
    }

    /// Whether the screen had gone a quiet time without a flush by `now`,
    /// within the limit.
    fn quiet_by(&self, now: Instant) -> bool {
        let quiet = self.last + QUIET;
        quiet <= now && quiet <= self.limit
    }
}

/// The screen, shared with a window in another process: a memory file that
/// holds it, as [`SHARED_BYTES`] says, and a stream that says which parts
/// changed. The stream never holds the device back. What it can't take now
/// waits, merged into one rectangle, for the next flush.
pub struct Shared {
    pixels: Mapping,
    /// Whether the mapping holds a [`SHARED_HINTS_BYTES`] mailbox after [`SHARED_BYTES`].
    has_hints: bool,
    /// The stream, written with `write(2)`, which the confined VMM may make.
    /// A `UnixStream` writes with `sendto`. Rust programs ignore `SIGPIPE`,
    /// so a window that is gone fails the write instead.
    damage: File,
    /// What changed that the stream hasn't taken yet.
    waiting: Option<Rect>,
    /// The end of a message that the stream took only part of.
    unsent: Vec<u8>,
    /// The window's end is gone, so nothing more is said.
    gone: bool,
}

impl Shared {
    /// Shares the screen through `file`, which holds at least
    /// [`SHARED_BYTES`] and can't shrink, and `damage`. It maps the file, so
    /// a process that will confine itself makes this first.
    pub fn new(file: &File, damage: UnixStream) -> io::Result<Self> {
        let len = file.metadata()?.len();
        if len < SHARED_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the shared screen's file is too small",
            ));
        }
        let has_hints = len >= (SHARED_BYTES + SHARED_HINTS_BYTES) as u64;
        let map_len = if has_hints {
            SHARED_BYTES + SHARED_HINTS_BYTES
        } else {
            SHARED_BYTES
        };
        damage.set_nonblocking(true)?;
        Ok(Self {
            pixels: Mapping::shared(file.as_fd(), map_len)?,
            has_hints,
            damage: File::from(OwnedFd::from(damage)),
            waiting: None,
            unsent: Vec::new(),
            gone: false,
        })
    }

    /// The screen's pixel bytes (`SHARED_BYTES`).
    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the mapping holds at least `SHARED_BYTES` readable and
        // writable bytes for as long as `self` lives, and this borrows `self`
        // mutably. Another process can read them meanwhile.
        unsafe { std::slice::from_raw_parts_mut(self.pixels.start(), SHARED_BYTES) }
    }

    /// Publishes `hints` into the shared seqlock mailbox page before signaling
    /// damage, if the shared file carries a hints page.
    fn write_hints(&self, hints: &[MotionHint]) {
        if !self.has_hints {
            return;
        }
        // SAFETY: `has_hints` guarantees the mapping has `SHARED_BYTES +
        // SHARED_HINTS_BYTES` bytes, `Mapping::shared` is page-aligned, and
        // `SHARED_BYTES` is a multiple of 4096, so the hints page is 4-byte
        // aligned for `AtomicU32` access.
        let words = unsafe {
            let ptr = self.pixels.start().add(SHARED_BYTES).cast::<AtomicU32>();
            std::slice::from_raw_parts(ptr, SHARED_HINTS_BYTES / 4)
        };
        let count = hints.len().min(MAX_MOTION_HINTS);
        let prev = words[0].load(Ordering::Relaxed);
        let odd = prev.wrapping_add(1) | 1;
        words[0].store(odd, Ordering::Relaxed);
        fence(Ordering::AcqRel);
        words[1].store(count as u32, Ordering::Relaxed);
        for (idx, &hint) in hints.iter().take(count).enumerate() {
            let base = 2 + idx * SHARED_HINT_WORDS;
            for (i, word) in hint_words(hint).into_iter().enumerate() {
                words[base + i].store(word, Ordering::Relaxed);
            }
        }
        words[0].store(odd.wrapping_add(1), Ordering::Release);
    }

    /// Says that `rect` of the screen changed, with what waited before it, and
    /// publishes bounded motion `hints` when no unsent damage is coalesced.
    fn changed(&mut self, rect: Rect, hints: &[MotionHint]) {
        let coalesced = self.waiting.is_some() || !self.unsent.is_empty();
        self.write_hints(if coalesced { &[] } else { hints });
        self.waiting = Some(self.waiting.map_or(rect, |waiting| waiting.union(rect)));
        if self.gone {
            return;
        }
        if self.unsent.is_empty()
            && let Some(rect) = self.waiting.take()
        {
            self.unsent = damage_message(rect).to_vec();
        }
        while !self.unsent.is_empty() {
            match self.damage.write(&self.unsent) {
                Ok(written) => drop(self.unsent.drain(..written)),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.gone = true;
                    return;
                }
            }
            if self.unsent.is_empty()
                && let Some(rect) = self.waiting.take()
            {
                self.unsent = damage_message(rect).to_vec();
            }
        }
    }
}

/// The message that says `rect` of the screen changed.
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

struct Resource {
    width: u32,
    height: u32,
    format: Format,
    pixels: Box<[u8]>,
    backing: Option<Backing>,
}

/// Guest memory, proven to lie inside it, that the guest attached to a
/// resource.
struct Backing {
    pieces: Vec<Piece>,
    len: u64,
}

struct Piece {
    /// Where the piece starts in the backing.
    start: u64,
    address: u64,
    len: u64,
}

/// Which resource the scanout shows, and which part of it.
struct Scanout {
    resource: u32,
    rect: Rect,
}

/// A rectangle of pixels: its top left corner, and its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Where red, green, and blue lie in a pixel's four bytes.
#[derive(Clone, Copy)]
struct Format([usize; 3]);

enum Answer {
    Ok,
    DisplayInfo,
    Error(u32),
}

impl Default for Gpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Gpu {
    pub fn new() -> Self {
        let mut config = Vec::new();
        // `events_read`, `events_clear`, `num_scanouts`, and `num_capsets`.
        for field in [0_u32, 0, 1, 0] {
            config.extend(field.to_le_bytes());
        }
        Self {
            transport: Transport::new(DEVICE_ID, 0, config, QUEUES, QUEUE_SIZE),
            resources: BTreeMap::new(),
            bytes: 0,
            pieces: 0,
            scanout: None,
            screen: None,
            shared: None,
            pending_hints: Vec::new(),
            drawn: 0,
        }
    }

    /// The device, with its screen shared through `shared` too.
    pub fn sharing(shared: Shared) -> Self {
        Self {
            shared: Some(shared),
            ..Self::new()
        }
    }

    /// The VMM's copy of the screen, as the guest last flushed it: `WIDTH` by
    /// `HEIGHT` pixels, row by row from the top left, each one byte of red,
    /// green, and blue. `None` until the guest's first flush of the scanout.
    pub fn screen(&self) -> Option<&[u8]> {
        self.screen.as_deref()
    }

    /// The VMM's copy of the screen as a PNG, which is black until the
    /// guest's first flush of the scanout.
    pub fn screenshot(&self) -> Vec<u8> {
        png(self.screen().unwrap_or_default(), WIDTH, HEIGHT)
    }

    /// How many flushes have reached the screen, which only grows. A flush
    /// the device refuses, or of a resource off the scanout, isn't one.
    pub fn drawn(&self) -> u64 {
        self.drawn
    }

    /// Handles a guest read of the device's registers.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        self.transport.read(offset, data);
    }

    /// Handles a guest write to the device's registers, and serves every
    /// command on the queue it notifies. Returns true if the guest should get
    /// an interrupt.
    pub fn write(&mut self, memory: &GuestMemory, offset: u64, data: &[u8]) -> bool {
        let notified = self.transport.write(offset, data);
        if offset == STATUS && self.transport.status() == 0 {
            // A reset forgets what the driver made, but not what it showed.
            self.resources.clear();
            self.bytes = 0;
            self.pieces = 0;
            self.scanout = None;
            self.pending_hints.clear();
        }
        let Some(index) = notified.map(usize::from) else {
            return false;
        };
        Transport::drain(
            self,
            |gpu| &mut gpu.transport,
            memory,
            index,
            |gpu, chain| match index {
                CONTROL => gpu.serve(memory, chain),
                _ => 0,
            },
        )
    }

    /// Carries out one command, and answers it. Returns how many bytes of
    /// answer it wrote. An answer that doesn't fit becomes an error, and a
    /// chain with no room for a header gets none.
    fn serve(&mut self, memory: &GuestMemory, chain: &Chain) -> u32 {
        let mut header = [0; HEADER];
        let answer = match chain.read(memory, 0, &mut header) {
            true => self.command(memory, chain, &header),
            false => Answer::Error(ERR_UNSPEC),
        };
        let mut bytes = answered(&header, answer);
        let room = chain.writable_len();
        if bytes.len() > room {
            bytes = answered(&header, Answer::Error(ERR_UNSPEC));
        }
        match room >= HEADER && chain.write(memory, 0, &bytes) {
            true => bytes.len() as u32,
            false => 0,
        }
    }

    fn command(&mut self, memory: &GuestMemory, chain: &Chain, header: &[u8; HEADER]) -> Answer {
        let kind = u32_at(header, 0);
        let body = |len: usize| {
            let mut body = vec![0; len];
            chain.read(memory, HEADER, &mut body).then_some(body)
        };
        let len = match kind {
            GET_DISPLAY_INFO => 0,
            RESOURCE_CREATE_2D => 16,
            RESOURCE_UNREF | RESOURCE_ATTACH_BACKING | RESOURCE_DETACH_BACKING => 8,
            SET_SCANOUT | RESOURCE_FLUSH => 24,
            TRANSFER_TO_HOST_2D => 32,
            _ => return Answer::Error(ERR_UNSPEC),
        };
        let Some(body) = body(len) else {
            return Answer::Error(ERR_UNSPEC);
        };
        let result = match kind {
            GET_DISPLAY_INFO => return Answer::DisplayInfo,
            RESOURCE_CREATE_2D => self.create(
                u32_at(&body, 0),
                u32_at(&body, 4),
                u32_at(&body, 8),
                u32_at(&body, 12),
            ),
            RESOURCE_UNREF => self.unref(u32_at(&body, 0)),
            SET_SCANOUT => self.set_scanout(rect_at(&body), u32_at(&body, 16), u32_at(&body, 20)),
            RESOURCE_FLUSH => self.flush(rect_at(&body), u32_at(&body, 16)),
            TRANSFER_TO_HOST_2D => {
                let offset = u64::from(u32_at(&body, 16)) | u64::from(u32_at(&body, 20)) << 32;
                self.transfer(memory, rect_at(&body), offset, u32_at(&body, 24))
            }
            RESOURCE_ATTACH_BACKING => {
                self.attach(memory, chain, u32_at(&body, 0), u32_at(&body, 4))
            }
            _ => self.detach(u32_at(&body, 0)),
        };
        match result {
            Ok(()) => Answer::Ok,
            Err(error) => Answer::Error(error),
        }
    }

    fn create(&mut self, id: u32, format: u32, width: u32, height: u32) -> Result<(), u32> {
        if id == 0 || self.resources.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        let format = Format::of(format).ok_or(ERR_INVALID_PARAMETER)?;
        if width == 0 || height == 0 {
            return Err(ERR_INVALID_PARAMETER);
        }
        let bytes = (u64::from(width) * u64::from(height))
            .checked_mul(u64::from(BYTES_PER_PIXEL))
            .filter(|bytes| *bytes <= MAX_BYTES - self.bytes);
        let Some(bytes) = bytes.filter(|_| self.resources.len() < MAX_RESOURCES) else {
            return Err(ERR_OUT_OF_MEMORY);
        };
        self.bytes += bytes;
        let resource = Resource {
            width,
            height,
            format,
            pixels: vec![0; bytes as usize].into_boxed_slice(),
            backing: None,
        };
        self.resources.insert(id, resource);
        Ok(())
    }

    fn unref(&mut self, id: u32) -> Result<(), u32> {
        let resource = self.resources.remove(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        self.bytes -= resource.pixels.len() as u64;
        self.pieces -= resource.backing.map_or(0, |backing| backing.pieces.len());
        if self
            .scanout
            .as_ref()
            .is_some_and(|shown| shown.resource == id)
        {
            self.scanout = None;
        }
        Ok(())
    }

    fn set_scanout(&mut self, rect: Rect, scanout: u32, id: u32) -> Result<(), u32> {
        if scanout != 0 {
            return Err(ERR_INVALID_SCANOUT_ID);
        }
        if id == 0 {
            self.scanout = None;
            return Ok(());
        }
        let resource = self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if !resource.holds(rect) {
            return Err(ERR_INVALID_PARAMETER);
        }
        self.scanout = Some(Scanout { resource: id, rect });
        Ok(())
    }

    /// Copies the part of `rect` that the scanout shows into the screen.
    fn flush(&mut self, rect: Rect, id: u32) -> Result<(), u32> {
        let resource = self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if !resource.holds(rect) {
            return Err(ERR_INVALID_PARAMETER);
        }
        let Some(shown) = self.scanout.as_ref().filter(|shown| shown.resource == id) else {
            return Ok(());
        };
        let screen = self
            .screen
            .get_or_insert_with(|| vec![0; (WIDTH * HEIGHT * 3) as usize].into_boxed_slice());
        // The scanout's part of the resource starts at the screen's corner.
        let left = rect.x.max(shown.rect.x);
        let top = rect.y.max(shown.rect.y);
        let right = (rect.x + rect.width)
            .min(shown.rect.x + shown.rect.width)
            .min(shown.rect.x + WIDTH);
        let bottom = (rect.y + rect.height)
            .min(shown.rect.y + shown.rect.height)
            .min(shown.rect.y + HEIGHT);
        let [red, green, blue] = resource.format.0;
        let mut shared = self.shared.as_mut().map(Shared::pixels);
        for y in top..bottom {
            let row = (y * resource.width) as usize;
            let screen_row = ((y - shown.rect.y) * WIDTH) as usize;
            for x in left..right {
                let from = (row + x as usize) * BYTES_PER_PIXEL as usize;
                let pixel = &resource.pixels[from..from + BYTES_PER_PIXEL as usize];
                let at = screen_row + (x - shown.rect.x) as usize;
                screen[at * 3..at * 3 + 3].copy_from_slice(&[
                    pixel[red],
                    pixel[green],
                    pixel[blue],
                ]);
                if let Some(shared) = &mut shared {
                    let to = at * BYTES_PER_PIXEL as usize;
                    shared[to..to + 4].copy_from_slice(&[pixel[blue], pixel[green], pixel[red], 0]);
                }
            }
        }
        if left >= right || top >= bottom {
            return Ok(());
        }
        let hints = std::mem::take(&mut self.pending_hints);
        self.drawn += 1;
        if let Some(shared) = &mut self.shared {
            shared.changed(
                Rect {
                    x: left - shown.rect.x,
                    y: top - shown.rect.y,
                    width: right - left,
                    height: bottom - top,
                },
                &hints,
            );
        }
        Ok(())
    }

    /// Copies `rect` from the backing into the resource. Each row starts a
    /// whole resource row after the one before, from `offset` on.
    fn transfer(
        &mut self,
        memory: &GuestMemory,
        rect: Rect,
        offset: u64,
        id: u32,
    ) -> Result<(), u32> {
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        let backing = resource.backing.as_ref().ok_or(ERR_UNSPEC)?;
        if !resource.holds(rect) {
            return Err(ERR_INVALID_PARAMETER);
        }
        let stride = u64::from(resource.width) * u64::from(BYTES_PER_PIXEL);
        let len = u64::from(rect.width) * u64::from(BYTES_PER_PIXEL);
        // Rows only move forward, so the last row ends furthest in.
        let end = u64::from(rect.height.saturating_sub(1))
            .checked_mul(stride)
            .and_then(|last| last.checked_add(offset)?.checked_add(len));
        if end.is_none_or(|end| end > backing.len) {
            return Err(ERR_INVALID_PARAMETER);
        }
        for row in 0..u64::from(rect.height) {
            let to = ((u64::from(rect.y) + row) * stride
                + u64::from(rect.x) * u64::from(BYTES_PER_PIXEL)) as usize;
            let pixels = &mut resource.pixels[to..to + len as usize];
            if !backing.read(memory, offset + row * stride, pixels) {
                return Err(ERR_UNSPEC);
            }
        }
        let is_scanout = self
            .scanout
            .as_ref()
            .is_some_and(|shown| shown.resource == id);
        if !is_scanout
            && rect.x == 0
            && rect.y == 0
            && rect.height == 1
            && resource.height == 1
            && let Some(hints) = decode_motion_hints(&resource.pixels)
        {
            self.pending_hints = hints;
        }
        Ok(())
    }

    fn attach(
        &mut self,
        memory: &GuestMemory,
        chain: &Chain,
        id: u32,
        count: u32,
    ) -> Result<(), u32> {
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if resource.backing.is_some() || count as usize > MAX_PIECES - self.pieces {
            return Err(ERR_UNSPEC);
        }
        let mut entries = vec![0; count as usize * PIECE];
        if !chain.read(memory, HEADER + 8, &mut entries) {
            return Err(ERR_UNSPEC);
        }
        let mut pieces = Vec::with_capacity(count as usize);
        let mut start = 0;
        for entry in entries.as_chunks::<PIECE>().0 {
            let address = u64::from(u32_at(entry, 0)) | u64::from(u32_at(entry, 4)) << 32;
            let len = u32_at(entry, 8);
            if memory.check(address, len as usize).is_err() {
                return Err(ERR_UNSPEC);
            }
            pieces.push(Piece {
                start,
                address,
                len: u64::from(len),
            });
            start += u64::from(len);
        }
        self.pieces += pieces.len();
        resource.backing = Some(Backing { pieces, len: start });
        Ok(())
    }

    fn detach(&mut self, id: u32) -> Result<(), u32> {
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        let backing = resource.backing.take().ok_or(ERR_UNSPEC)?;
        self.pieces -= backing.pieces.len();
        Ok(())
    }
}

impl Rect {
    /// The whole screen.
    pub const SCREEN: Rect = Rect {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
    };

    /// The smallest rectangle that holds both.
    pub fn union(self, other: Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

impl Resource {
    /// Whether `rect` is a part of the resource with at least one pixel.
    fn holds(&self, rect: Rect) -> bool {
        let fits = |start: u32, len: u32, size: u32| {
            len > 0 && start.checked_add(len).is_some_and(|end| end <= size)
        };
        fits(rect.x, rect.width, self.width) && fits(rect.y, rect.height, self.height)
    }
}

impl Backing {
    /// Fills `bytes` from `offset` on in the backing, which holds them all.
    fn read(&self, memory: &GuestMemory, mut offset: u64, mut bytes: &mut [u8]) -> bool {
        let mut at = self.pieces.partition_point(|piece| piece.start <= offset);
        while !bytes.is_empty() {
            let Some(piece) = at.checked_sub(1).and_then(|at| self.pieces.get(at)) else {
                return false;
            };
            let skip = offset - piece.start;
            let take = (piece.len - skip).min(bytes.len() as u64) as usize;
            let (now, later) = bytes.split_at_mut(take);
            if memory.read(piece.address + skip, now).is_err() {
                return false;
            }
            bytes = later;
            offset += take as u64;
            at += 1;
        }
        true
    }
}

impl Format {
    /// The formats that the driver may give a 2D resource, all of four
    /// bytes a pixel, with or without alpha, which the scanout ignores.
    fn of(code: u32) -> Option<Self> {
        let places = match code {
            // B8G8R8A8 and B8G8R8X8, which Linux uses for XRGB8888.
            1 | 2 => [2, 1, 0],
            // A8R8G8B8 and X8R8G8B8.
            3 | 4 => [1, 2, 3],
            // R8G8B8A8 and R8G8B8X8.
            67 | 134 => [0, 1, 2],
            // X8B8G8R8 and A8B8G8R8.
            68 | 121 => [3, 2, 1],
            _ => return None,
        };
        Some(Self(places))
    }
}

/// The bytes that answer a command with `header`: its fence, if it asked
/// for one, then what the answer holds.
fn answered(header: &[u8; HEADER], answer: Answer) -> Vec<u8> {
    let kind = match answer {
        Answer::Ok => OK_NODATA,
        Answer::DisplayInfo => OK_DISPLAY_INFO,
        Answer::Error(error) => error,
    };
    let mut bytes = header.to_vec();
    bytes[..4].copy_from_slice(&kind.to_le_bytes());
    bytes[4..8].copy_from_slice(&(u32_at(header, 4) & FLAG_FENCE).to_le_bytes());
    if let Answer::DisplayInfo = answer {
        let mut modes = [0; MODES * MODE];
        // The one scanout: its rectangle, and that it is enabled.
        for (at, field) in [(8, WIDTH), (12, HEIGHT), (16, 1)] {
            modes[at..at + 4].copy_from_slice(&field.to_le_bytes());
        }
        bytes.extend(modes);
    }
    bytes
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn rect_at(body: &[u8]) -> Rect {
    Rect {
        x: u32_at(body, 0),
        y: u32_at(body, 4),
        width: u32_at(body, 8),
        height: u32_at(body, 12),
    }
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Eight bits for each of red, green, and blue.
const PNG_DEPTH: u8 = 8;
const PNG_RGB: u8 = 2;
/// The rows go unfiltered. Screens of flat areas and text deflate well
/// without, and the fastest level keeps a screenshot short of the guest's
/// pace.
const PNG_NO_FILTER: u8 = 0;
const PNG_LEVEL: u8 = 1;

/// `width` by `height` pixels of `rgb`, row by row from the top left, each
/// one byte of red, green, and blue, as a PNG. Pixels past the end of `rgb`
/// are black. `width` and `height` are each at least 1, as a PNG's are.
pub fn png(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 3;
    let mut rows = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        rows.push(PNG_NO_FILTER);
        let start = rows.len();
        let line = rgb.get(y * row..).unwrap_or_default();
        rows.extend_from_slice(&line[..row.min(line.len())]);
        rows.resize(start + row, 0);
    }
    let mut header = Vec::with_capacity(13);
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    // The depth, the color type, and the standard compression, filtering,
    // and no interlace.
    header.extend([PNG_DEPTH, PNG_RGB, 0, 0, 0]);
    let data = miniz_oxide::deflate::compress_to_vec_zlib(&rows, PNG_LEVEL);
    let mut png = PNG_SIGNATURE.to_vec();
    for (kind, body) in [(b"IHDR", &header[..]), (b"IDAT", &data), (b"IEND", &[])] {
        png.extend((body.len() as u32).to_be_bytes());
        let start = png.len();
        png.extend(kind);
        png.extend(body);
        png.extend(crc32(&png[start..]).to_be_bytes());
    }
    png
}

/// The CRC-32 that PNG and zlib use, a byte at a time.
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut at = 0;
        while at < 256 {
            let mut value = at as u32;
            let mut bit = 0;
            while bit < 8 {
                value = match value & 1 {
                    1 => 0xedb8_8320 ^ (value >> 1),
                    _ => value >> 1,
                };
                bit += 1;
            }
            table[at] = value;
            at += 1;
        }
        table
    };
    !bytes.iter().fold(!0, |crc, byte| {
        TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u16 = 64;
    const QUEUE_SELECT: u64 = 0x030;
    const QUEUE_NUM: u64 = 0x038;
    const QUEUE_READY: u64 = 0x044;
    const QUEUE_NOTIFY: u64 = 0x050;
    const QUEUE_DESC: u64 = 0x080;
    const QUEUE_DRIVER: u64 = 0x090;
    const QUEUE_DEVICE: u64 = 0x0a0;
    const DEVICE_ID_REGISTER: u64 = 0x008;
    const DEVICE_FEATURES: u64 = 0x010;
    const DEVICE_FEATURES_SELECT: u64 = 0x014;
    const CONFIG: u64 = 0x100;
    const DRIVER_OK: u32 = 4;
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;
    /// Each queue's tables, a page apart.
    const TABLES: u64 = 0x1_0000;
    const COMMAND: u64 = 0x2_0000;
    /// Below the command, which can run on for a megabyte.
    const ANSWER: u64 = 0x1_8000;
    /// Where the tests' backings start.
    const BACKING: u64 = 0x40_0000;
    const MEMORY: usize = 16 << 20;
    const B8G8R8X8: u32 = 2;

    fn table(queue: u16) -> u64 {
        TABLES + u64::from(queue) * 0x3000
    }

    fn available(queue: u16) -> u64 {
        table(queue) + 0x1000
    }

    fn used(queue: u16) -> u64 {
        table(queue) + 0x2000
    }

    /// A fake guest driver, which writes the rings as Linux would.
    struct Driver {
        memory: GuestMemory,
        device: Gpu,
        published: [u16; 2],
    }

    impl Driver {
        fn new() -> Self {
            Self::with(Gpu::new())
        }

        fn with(device: Gpu) -> Self {
            let mut driver = Self {
                memory: GuestMemory::new(MEMORY).unwrap(),
                device,
                published: [0; 2],
            };
            driver.start();
            driver
        }

        /// Sets up both queues, and says the driver is ready.
        fn start(&mut self) {
            let driver = self;
            for queue in 0..QUEUES as u16 {
                driver.set(QUEUE_SELECT, u32::from(queue));
                driver.set(QUEUE_NUM, u32::from(SIZE));
                driver.set(QUEUE_DESC, table(queue) as u32);
                driver.set(QUEUE_DRIVER, available(queue) as u32);
                driver.set(QUEUE_DEVICE, used(queue) as u32);
                driver.set(QUEUE_READY, 1);
            }
            driver.set(STATUS, DRIVER_OK);
        }

        fn set(&mut self, offset: u64, value: u32) -> bool {
            self.device
                .write(&self.memory, offset, &value.to_le_bytes())
        }

        fn get(&mut self, offset: u64) -> u32 {
            let mut data = [0; 4];
            self.device.read(offset, &mut data);
            u32::from_le_bytes(data)
        }

        /// Sends a chain of `buffers`, each an address, a length, and
        /// whether the device writes it, on `queue`, and returns the used
        /// length.
        fn chain(&mut self, queue: u16, buffers: &[(u64, u32, bool)]) -> u32 {
            for (index, (address, len, writable)) in buffers.iter().enumerate() {
                let at = table(queue) + index as u64 * 16;
                let mut flags = if *writable { WRITE } else { 0 };
                if index + 1 < buffers.len() {
                    flags |= NEXT;
                }
                self.memory.write(at, &address.to_le_bytes()).unwrap();
                self.memory.write(at + 8, &len.to_le_bytes()).unwrap();
                self.memory.write(at + 12, &flags.to_le_bytes()).unwrap();
                let next = index as u16 + 1;
                self.memory.write(at + 14, &next.to_le_bytes()).unwrap();
            }
            let published = &mut self.published[usize::from(queue)];
            let slot = u64::from(*published % SIZE);
            self.memory
                .write(available(queue) + 4 + slot * 2, &0_u16.to_le_bytes())
                .unwrap();
            *published += 1;
            let index = *published;
            self.memory
                .write(available(queue) + 2, &index.to_le_bytes())
                .unwrap();
            assert!(
                self.set(QUEUE_NOTIFY, u32::from(queue)),
                "the chain got no interrupt"
            );
            let mut len = [0; 4];
            self.memory
                .read(used(queue) + 4 + slot * 8 + 4, &mut len)
                .unwrap();
            u32::from_le_bytes(len)
        }

        /// Sends a command of `kind` with `body`, and returns the answer's
        /// type.
        fn send(&mut self, kind: u32, body: &[u8]) -> u32 {
            self.answer(&command(kind, 0, body), HEADER as u32)[..4]
                .try_into()
                .map(u32::from_le_bytes)
                .unwrap()
        }

        /// Sends `request`, with room for `room` bytes of answer, and returns
        /// the answer.
        fn answer(&mut self, request: &[u8], room: u32) -> Vec<u8> {
            self.memory.write(COMMAND, request).unwrap();
            self.memory.write(ANSWER, &[0xff; 512]).unwrap();
            let len = self.chain(
                0,
                &[(COMMAND, request.len() as u32, false), (ANSWER, room, true)],
            );
            let mut answer = vec![0; len as usize];
            self.memory.read(ANSWER, &mut answer).unwrap();
            answer
        }

        fn create(&mut self, id: u32, width: u32, height: u32) -> u32 {
            self.send(RESOURCE_CREATE_2D, &words(&[id, B8G8R8X8, width, height]))
        }

        /// Attaches pieces of guest memory, each an address and a length.
        fn attach(&mut self, id: u32, pieces: &[(u64, u32)]) -> u32 {
            let mut body = words(&[id, pieces.len() as u32]);
            for (address, len) in pieces {
                body.extend(address.to_le_bytes());
                body.extend(words(&[*len, 0]));
            }
            self.send(RESOURCE_ATTACH_BACKING, &body)
        }

        fn set_scanout(&mut self, scanout: u32, id: u32, rect: [u32; 4]) -> u32 {
            let mut body = words(&rect);
            body.extend(words(&[scanout, id]));
            self.send(SET_SCANOUT, &body)
        }

        fn transfer(&mut self, id: u32, rect: [u32; 4], offset: u64) -> u32 {
            let mut body = words(&rect);
            body.extend(offset.to_le_bytes());
            body.extend(words(&[id, 0]));
            self.send(TRANSFER_TO_HOST_2D, &body)
        }

        fn flush(&mut self, id: u32, rect: [u32; 4]) -> u32 {
            let mut body = words(&rect);
            body.extend(words(&[id, 0]));
            self.send(RESOURCE_FLUSH, &body)
        }

        /// A screen-sized resource `id`, backed at `BACKING` in pieces of a
        /// page, on the scanout.
        fn shown(&mut self, id: u32) {
            assert_eq!(self.create(id, WIDTH, HEIGHT), OK_NODATA);
            let size = WIDTH * HEIGHT * BYTES_PER_PIXEL;
            let pages: Vec<(u64, u32)> = (0..size.div_ceil(4096))
                .map(|page| (BACKING + u64::from(page) * 4096, 4096))
                .collect();
            assert_eq!(self.attach(id, &pages), OK_NODATA);
            assert_eq!(self.set_scanout(0, id, SCREEN), OK_NODATA);
        }

        /// Draws `pixel`'s value at each place into the backing, as
        /// B8G8R8X8, which is XRGB8888 on a little-endian machine.
        fn draw(&self, pixel: impl Fn(u32, u32) -> u32) {
            let mut bytes = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    bytes.extend(pixel(x, y).to_le_bytes());
                }
            }
            self.memory.write(BACKING, &bytes).unwrap();
        }
    }

    const SCREEN: [u32; 4] = [0, 0, WIDTH, HEIGHT];

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn command(kind: u32, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = words(&[kind, flags]);
        bytes.extend(0x1234_5678_9abc_def0_u64.to_le_bytes());
        bytes.extend(words(&[7, 0]));
        bytes.extend(body);
        bytes
    }

    fn pattern(x: u32, y: u32) -> u32 {
        (x & 0xff) << 16 | (y & 0xff) << 8 | (x >> 8 | (y >> 8) << 4)
    }

    /// The screen as `pixel` draws it, as red, green, and blue bytes.
    fn screen_of(pixel: impl Fn(u32, u32) -> u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let [blue, green, red, _] = pixel(x, y).to_le_bytes();
                bytes.extend([red, green, blue]);
            }
        }
        bytes
    }

    #[test]
    fn the_device_has_one_scanout_and_offers_no_3d_edid_or_blobs() {
        let mut driver = Driver::new();
        assert_eq!(driver.get(DEVICE_ID_REGISTER), 16);
        assert_eq!(driver.get(DEVICE_FEATURES), 0);
        driver.set(DEVICE_FEATURES_SELECT, 1);
        // Only VIRTIO_F_VERSION_1.
        assert_eq!(driver.get(DEVICE_FEATURES), 1);
        assert_eq!(driver.get(CONFIG + 8), 1, "scanouts");
        assert_eq!(driver.get(CONFIG + 12), 0, "capability sets");
    }

    #[test]
    fn display_info_reports_one_enabled_scanout_of_1280_by_800() {
        let mut driver = Driver::new();
        let answer = driver.answer(&command(GET_DISPLAY_INFO, 0, &[]), 512);
        assert_eq!(answer.len(), HEADER + MODES * MODE);
        assert_eq!(u32_at(&answer, 0), OK_DISPLAY_INFO);
        let first = &answer[HEADER..HEADER + MODE];
        assert_eq!(first, words(&[0, 0, 1280, 800, 1, 0]));
        assert!(answer[HEADER + MODE..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_fence_and_its_context_come_back_with_the_answer() {
        let mut driver = Driver::new();
        let answer = driver.answer(&command(GET_DISPLAY_INFO, FLAG_FENCE | 2, &[]), 512);
        assert_eq!(u32_at(&answer, 4), FLAG_FENCE);
        assert_eq!(answer[8..24], command(0, 0, &[])[8..24]);
        let answer = driver.answer(&command(RESOURCE_UNREF, 0, &words(&[9, 0])), 24);
        assert_eq!(u32_at(&answer, 4), 0);
    }

    #[test]
    fn a_drawn_screen_reaches_the_copy_once_flushed() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        assert_eq!(driver.transfer(1, SCREEN, 0), OK_NODATA);
        assert_eq!(driver.device.screen(), None, "nothing before the flush");
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.device.screen(), Some(&screen_of(pattern)[..]));
    }

    /// What `png` gives for a PNG, as red, green, and blue, and its size.
    fn decoded(png: &[u8]) -> Result<(Vec<u8>, u32, u32), png::DecodingError> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels)?;
        assert_eq!(
            (info.color_type, info.bit_depth),
            (png::ColorType::Rgb, png::BitDepth::Eight)
        );
        pixels.truncate(info.buffer_size());
        Ok((pixels, info.width, info.height))
    }

    #[test]
    fn only_a_flush_that_reaches_the_screen_counts_as_drawn() {
        let mut driver = Driver::new();
        driver.shown(1);
        assert_eq!(driver.create(2, 16, 16), OK_NODATA);
        assert_eq!(driver.flush(2, [0, 0, 16, 16]), OK_NODATA);
        assert_eq!(driver.flush(1, [0, 0, 1281, 1]), ERR_INVALID_PARAMETER);
        assert_eq!(driver.device.drawn(), 0);
        assert_eq!(driver.flush(1, [0, 0, 1, 1]), OK_NODATA);
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.device.drawn(), 2);
    }

    /// The time `millis` after `start`.
    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    // spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
    #[test]
    fn the_screen_settles_once_a_quiet_time_passes_with_no_flush() {
        let start = Instant::now();
        let settling = Settling::after(start);
        assert_eq!(settling.at(start), Settle::Until(after(start, 250)));
        assert_eq!(
            settling.at(after(start, 249)),
            Settle::Until(after(start, 250))
        );
        assert_eq!(settling.at(after(start, 250)), Settle::Settled);
        // A flush starts the quiet time again.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 100));
        assert_eq!(
            settling.at(after(start, 250)),
            Settle::Until(after(start, 350))
        );
        assert_eq!(
            settling.at(after(start, 349)),
            Settle::Until(after(start, 350))
        );
        assert_eq!(settling.at(after(start, 350)), Settle::Settled);
        // A quiet time that ended before a flush counts, though nobody
        // looked until after the flush.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 250));
        settling.drawn(after(start, 251));
        assert_eq!(settling.at(after(start, 251)), Settle::Settled);
    }

    // spec(OS): If the screen is still changing 3 seconds after the action sent its last input, as with a video or a spinner, the action returns anyway and says so.
    #[test]
    fn a_screen_that_keeps_changing_is_unsettled_at_the_limit() {
        let start = Instant::now();
        let mut settling = Settling::after(start);
        for millis in (200..3000).step_by(200) {
            settling.drawn(after(start, millis));
        }
        assert_eq!(
            settling.at(after(start, 2999)),
            Settle::Until(after(start, 3000))
        );
        assert_eq!(settling.at(after(start, 3000)), Settle::Unsettled);
        // A quiet time that ends after the limit doesn't count, whenever
        // anybody looks.
        assert_eq!(settling.at(after(start, 60_000)), Settle::Unsettled);
        settling.drawn(after(start, 60_000));
        assert_eq!(settling.at(after(start, 60_000)), Settle::Unsettled);
        // One that ends at the limit does.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 2750));
        assert_eq!(settling.at(after(start, 3000)), Settle::Settled);
    }

    #[test]
    fn a_screenshot_is_the_vmm_s_copy_of_the_screen_as_a_png() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        driver.flush(1, SCREEN);
        let screenshot = driver.device.screenshot();
        assert_eq!(
            decoded(&screenshot).unwrap(),
            (screen_of(pattern), WIDTH, HEIGHT)
        );
    }

    #[test]
    fn a_screenshot_before_the_first_flush_is_black() {
        let screenshot = Gpu::new().screenshot();
        let black = vec![0; (WIDTH * HEIGHT * 3) as usize];
        assert_eq!(decoded(&screenshot).unwrap(), (black, WIDTH, HEIGHT));
    }

    #[test]
    fn any_size_of_image_decodes_to_its_pixels_and_black_past_their_end() {
        let rgb: Vec<u8> = (0..=255).cycle().take(3 * 7 * 5).collect();
        for (width, height) in [(1, 1), (7, 5), (5, 7), (1, 105), (300, 2)] {
            let (pixels, ..) = decoded(&png(&rgb, width, height)).unwrap();
            let mut expected = rgb.clone();
            expected.resize((3 * width * height) as usize, 0);
            expected.truncate((3 * width * height) as usize);
            assert_eq!(pixels, expected, "{width} by {height}");
        }
    }

    #[test]
    fn the_oracle_refuses_a_png_whose_checksum_is_wrong() {
        let mut screenshot = png(&[1, 2, 3], 1, 1);
        decoded(&screenshot).unwrap();
        // The last byte of the image data's checksum.
        let at = screenshot.len() - 12 - 1;
        screenshot[at] ^= 1;
        assert!(decoded(&screenshot).is_err());
    }

    #[test]
    fn the_screen_changes_only_on_a_flush() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        driver.flush(1, SCREEN);
        driver.draw(|x, y| !pattern(x, y));
        assert_eq!(driver.transfer(1, SCREEN, 0), OK_NODATA);
        assert_eq!(driver.device.screen(), Some(&screen_of(pattern)[..]));
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(
            driver.device.screen(),
            Some(&screen_of(|x, y| !pattern(x, y))[..])
        );
    }

    #[test]
    fn a_flush_shows_what_was_transferred_and_not_the_backing_since() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        driver.draw(|_, _| 0x00ff_ffff);
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.device.screen(), Some(&screen_of(pattern)[..]));
    }

    #[test]
    fn a_part_transferred_and_flushed_lands_in_its_place() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        let part = [100, 50, 30, 20];
        let offset = u64::from(50 * WIDTH + 100) * 4;
        assert_eq!(driver.transfer(1, part, offset), OK_NODATA);
        assert_eq!(driver.flush(1, part), OK_NODATA);
        let inside = |x: u32, y: u32| (100..130).contains(&x) && (50..70).contains(&y);
        let expected = |x, y| if inside(x, y) { pattern(x, y) } else { 0 };
        assert_eq!(driver.device.screen(), Some(&screen_of(expected)[..]));
    }

    #[test]
    fn the_scanout_shows_its_part_of_a_larger_resource_from_the_corner() {
        let mut driver = Driver::new();
        assert_eq!(driver.create(1, WIDTH + 10, HEIGHT + 4), OK_NODATA);
        let stride = (WIDTH + 10) * 4;
        assert_eq!(
            driver.attach(1, &[(BACKING, stride * (HEIGHT + 4))]),
            OK_NODATA
        );
        let mut bytes = Vec::new();
        for y in 0..HEIGHT + 4 {
            for x in 0..WIDTH + 10 {
                bytes.extend(pattern(x, y).to_le_bytes());
            }
        }
        driver.memory.write(BACKING, &bytes).unwrap();
        let whole = [0, 0, WIDTH + 10, HEIGHT + 4];
        assert_eq!(driver.transfer(1, whole, 0), OK_NODATA);
        assert_eq!(driver.set_scanout(0, 1, [10, 4, WIDTH, HEIGHT]), OK_NODATA);
        assert_eq!(driver.flush(1, whole), OK_NODATA);
        let expected = screen_of(|x, y| pattern(x + 10, y + 4));
        assert_eq!(driver.device.screen(), Some(&expected[..]));
    }

    #[test]
    fn each_format_reaches_the_screen_as_red_green_and_blue() {
        // A pixel's bytes in memory, and the red, green, and blue they hold.
        let bytes = [0x11, 0x22, 0x33, 0x44];
        let cases = [
            (1, [0x33, 0x22, 0x11]),
            (2, [0x33, 0x22, 0x11]),
            (3, [0x22, 0x33, 0x44]),
            (4, [0x22, 0x33, 0x44]),
            (67, [0x11, 0x22, 0x33]),
            (134, [0x11, 0x22, 0x33]),
            (68, [0x44, 0x33, 0x22]),
            (121, [0x44, 0x33, 0x22]),
        ];
        for (format, rgb) in cases {
            let mut driver = Driver::new();
            let body = words(&[1, format, 1, 1]);
            assert_eq!(driver.send(RESOURCE_CREATE_2D, &body), OK_NODATA);
            driver.memory.write(BACKING, &bytes).unwrap();
            assert_eq!(driver.attach(1, &[(BACKING, 4)]), OK_NODATA);
            assert_eq!(driver.transfer(1, [0, 0, 1, 1], 0), OK_NODATA);
            assert_eq!(driver.set_scanout(0, 1, [0, 0, 1, 1]), OK_NODATA);
            assert_eq!(driver.flush(1, [0, 0, 1, 1]), OK_NODATA);
            assert_eq!(driver.device.screen().unwrap()[..3], rgb, "format {format}");
        }
    }

    #[test]
    fn a_format_of_another_size_is_refused() {
        let mut driver = Driver::new();
        for format in [0, 5, 100, u32::MAX] {
            let body = words(&[1, format, 16, 16]);
            assert_eq!(
                driver.send(RESOURCE_CREATE_2D, &body),
                ERR_INVALID_PARAMETER
            );
        }
    }

    #[test]
    fn a_flush_of_a_resource_off_the_scanout_writes_nothing() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.create(2, 16, 16);
        assert_eq!(driver.flush(2, [0, 0, 16, 16]), OK_NODATA);
        assert_eq!(driver.set_scanout(0, 0, [0; 4]), OK_NODATA);
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.device.screen(), None);
    }

    #[test]
    fn a_freed_resource_leaves_the_scanout_and_keeps_the_screen() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        driver.flush(1, SCREEN);
        assert_eq!(driver.send(RESOURCE_UNREF, &words(&[1, 0])), OK_NODATA);
        driver.shown(1);
        assert_eq!(driver.flush(1, [0, 0, 1, 1]), OK_NODATA);
        let expected = screen_of(|x, y| if x + y == 0 { 0 } else { pattern(x, y) });
        assert_eq!(driver.device.screen(), Some(&expected[..]));
    }

    #[test]
    fn commands_beyond_2d_are_errors() {
        let mut driver = Driver::new();
        // Capability sets, EDID, a UUID, a blob, a blob scanout, a 3D
        // context, and the cursor's commands, which belong on its own queue.
        for kind in [
            0x0108,
            0x0109,
            0x010a,
            0x010b,
            0x010c,
            0x010d,
            0x0200,
            0x0300,
            0x0301,
            0,
            u32::MAX,
        ] {
            assert_eq!(driver.send(kind, &[0; 64]), ERR_UNSPEC, "{kind:#x}");
        }
    }

    #[test]
    fn a_short_command_is_an_error_and_changes_nothing() {
        let mut driver = Driver::new();
        assert_eq!(
            driver.send(RESOURCE_CREATE_2D, &words(&[1, B8G8R8X8, 16])),
            ERR_UNSPEC
        );
        assert_eq!(driver.create(1, 16, 16), OK_NODATA);
        let answer = driver.answer(&[1, 1, 0, 0], 24);
        assert_eq!(answer, [&words(&[ERR_UNSPEC])[..], &[0; 20]].concat());
    }

    #[test]
    fn an_answer_too_big_for_its_room_is_an_error() {
        let mut driver = Driver::new();
        let answer = driver.answer(&command(GET_DISPLAY_INFO, 0, &[]), 100);
        assert_eq!(answer.len(), HEADER);
        assert_eq!(u32_at(&answer, 0), ERR_UNSPEC);
        assert!(
            driver
                .answer(&command(GET_DISPLAY_INFO, 0, &[]), 23)
                .is_empty()
        );
    }

    #[test]
    fn a_command_split_across_buffers_is_read_whole() {
        let mut driver = Driver::new();
        let request = command(RESOURCE_CREATE_2D, 0, &words(&[1, B8G8R8X8, 4, 4]));
        driver.memory.write(COMMAND, &request).unwrap();
        driver.memory.write(ANSWER, &[0xff; 24]).unwrap();
        let len = driver.chain(
            0,
            &[
                (COMMAND, 10, false),
                (COMMAND + 10, 20, false),
                (COMMAND + 30, 10, false),
                (ANSWER, 4, true),
                (ANSWER + 4, 20, true),
            ],
        );
        assert_eq!(len, 24);
        let mut kind = [0; 4];
        driver.memory.read(ANSWER, &mut kind).unwrap();
        assert_eq!(u32::from_le_bytes(kind), OK_NODATA);
        assert_eq!(driver.create(1, 4, 4), ERR_INVALID_RESOURCE_ID);
    }

    #[test]
    fn resource_ids_must_be_new_and_nonzero() {
        let mut driver = Driver::new();
        assert_eq!(driver.create(0, 16, 16), ERR_INVALID_RESOURCE_ID);
        assert_eq!(driver.create(1, 16, 16), OK_NODATA);
        assert_eq!(driver.create(1, 16, 16), ERR_INVALID_RESOURCE_ID);
        assert_eq!(driver.create(2, 0, 16), ERR_INVALID_PARAMETER);
        assert_eq!(driver.create(2, 16, 0), ERR_INVALID_PARAMETER);
    }

    #[test]
    fn each_command_on_a_missing_resource_is_an_error() {
        let mut driver = Driver::new();
        let rect = [0, 0, 1, 1];
        assert_eq!(
            driver.send(RESOURCE_UNREF, &words(&[1, 0])),
            ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(driver.attach(1, &[(BACKING, 4)]), ERR_INVALID_RESOURCE_ID);
        assert_eq!(
            driver.send(RESOURCE_DETACH_BACKING, &words(&[1, 0])),
            ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(driver.set_scanout(0, 1, rect), ERR_INVALID_RESOURCE_ID);
        assert_eq!(driver.transfer(1, rect, 0), ERR_INVALID_RESOURCE_ID);
        assert_eq!(driver.flush(1, rect), ERR_INVALID_RESOURCE_ID);
    }

    #[test]
    fn there_is_one_scanout() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        assert_eq!(
            driver.set_scanout(1, 1, [0, 0, 16, 16]),
            ERR_INVALID_SCANOUT_ID
        );
        assert_eq!(
            driver.set_scanout(u32::MAX, 0, [0; 4]),
            ERR_INVALID_SCANOUT_ID
        );
    }

    #[test]
    fn a_rectangle_must_lie_inside_its_resource() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        driver.attach(1, &[(BACKING, 16 * 16 * 4)]);
        for rect in [
            [0, 0, 17, 16],
            [0, 1, 16, 16],
            [16, 0, 1, 1],
            [0, 0, 0, 16],
            [0, 0, 16, 0],
            [u32::MAX, 0, 2, 1],
            [0, u32::MAX, 1, 2],
        ] {
            assert_eq!(
                driver.set_scanout(0, 1, rect),
                ERR_INVALID_PARAMETER,
                "{rect:?}"
            );
            assert_eq!(
                driver.transfer(1, rect, 0),
                ERR_INVALID_PARAMETER,
                "{rect:?}"
            );
            assert_eq!(driver.flush(1, rect), ERR_INVALID_PARAMETER, "{rect:?}");
        }
    }

    #[test]
    fn a_transfer_needs_a_backing_that_holds_every_row() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        let whole = [0, 0, 16, 16];
        assert_eq!(driver.transfer(1, whole, 0), ERR_UNSPEC);
        assert_eq!(driver.attach(1, &[(BACKING, 16 * 16 * 4 - 1)]), OK_NODATA);
        assert_eq!(driver.transfer(1, whole, 0), ERR_INVALID_PARAMETER);
        assert_eq!(driver.transfer(1, [0, 0, 16, 15], 63), OK_NODATA);
        assert_eq!(
            driver.transfer(1, [0, 0, 16, 15], 64),
            ERR_INVALID_PARAMETER
        );
        assert_eq!(
            driver.transfer(1, [0, 0, 1, 1], u64::MAX),
            ERR_INVALID_PARAMETER
        );
        assert_eq!(
            driver.transfer(1, [0, 0, 16, 2], u64::MAX - 64),
            ERR_INVALID_PARAMETER
        );
    }

    #[test]
    fn a_backing_outside_guest_memory_is_an_error() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        let end = MEMORY as u64;
        for piece in [(end, 1), (end - 4, 8), (1 << 40, 4096), (u64::MAX - 7, 16)] {
            assert_eq!(
                driver.attach(1, &[(BACKING, 64), piece]),
                ERR_UNSPEC,
                "{piece:?}"
            );
        }
        assert_eq!(
            driver.transfer(1, [0, 0, 16, 1], 0),
            ERR_UNSPEC,
            "no backing"
        );
        assert_eq!(driver.attach(1, &[(end - 1024, 1024)]), OK_NODATA);
    }

    #[test]
    fn a_resource_has_one_backing_at_a_time() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        assert_eq!(driver.attach(1, &[(BACKING, 1024)]), OK_NODATA);
        assert_eq!(driver.attach(1, &[(BACKING, 1024)]), ERR_UNSPEC);
        let detach = words(&[1, 0]);
        assert_eq!(driver.send(RESOURCE_DETACH_BACKING, &detach), OK_NODATA);
        assert_eq!(driver.send(RESOURCE_DETACH_BACKING, &detach), ERR_UNSPEC);
        assert_eq!(driver.transfer(1, [0, 0, 16, 16], 0), ERR_UNSPEC);
        assert_eq!(driver.attach(1, &[(BACKING, 1024)]), OK_NODATA);
    }

    #[test]
    fn backings_hold_a_bounded_number_of_pieces() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        driver.create(2, 16, 16);
        let pieces = vec![(BACKING, 0); MAX_PIECES];
        assert_eq!(driver.attach(1, &pieces[..MAX_PIECES - 1]), OK_NODATA);
        assert_eq!(driver.attach(2, &pieces[..2]), ERR_UNSPEC);
        assert_eq!(driver.attach(2, &pieces[..1]), OK_NODATA);
        assert_eq!(driver.send(RESOURCE_UNREF, &words(&[2, 0])), OK_NODATA);
        assert_eq!(
            driver.send(RESOURCE_DETACH_BACKING, &words(&[1, 0])),
            OK_NODATA
        );
        assert_eq!(driver.attach(1, &pieces), OK_NODATA);
        // A count far past the pieces sent is refused before any is read.
        driver.create(3, 16, 16);
        let body = words(&[3, u32::MAX]);
        assert_eq!(driver.send(RESOURCE_ATTACH_BACKING, &body), ERR_UNSPEC);
    }

    #[test]
    fn a_backing_with_fewer_pieces_than_it_says_is_an_error() {
        let mut driver = Driver::new();
        driver.create(1, 16, 16);
        let mut body = words(&[1, 2]);
        body.extend(BACKING.to_le_bytes());
        body.extend(words(&[64, 0]));
        assert_eq!(driver.send(RESOURCE_ATTACH_BACKING, &body), ERR_UNSPEC);
        assert_eq!(driver.transfer(1, [0, 0, 16, 1], 0), ERR_UNSPEC);
    }

    #[test]
    fn resources_are_bounded_in_count() {
        let mut driver = Driver::new();
        for id in 1..=MAX_RESOURCES as u32 {
            assert_eq!(driver.create(id, 1, 1), OK_NODATA);
        }
        assert_eq!(driver.create(1000, 1, 1), ERR_OUT_OF_MEMORY);
        assert_eq!(driver.send(RESOURCE_UNREF, &words(&[1, 0])), OK_NODATA);
        assert_eq!(driver.create(1000, 1, 1), OK_NODATA);
    }

    #[test]
    fn resources_are_bounded_in_bytes() {
        let mut driver = Driver::new();
        // Each holds a quarter of the bound.
        let side = 2048;
        for id in 1..=4 {
            assert_eq!(driver.create(id, side, side), OK_NODATA);
        }
        assert_eq!(driver.create(5, 1, 1), ERR_OUT_OF_MEMORY);
        assert_eq!(driver.create(5, u32::MAX, u32::MAX), ERR_OUT_OF_MEMORY);
        assert_eq!(driver.send(RESOURCE_UNREF, &words(&[4, 0])), OK_NODATA);
        assert_eq!(driver.create(5, side, side + 1), ERR_OUT_OF_MEMORY);
        assert_eq!(driver.create(5, side, side), OK_NODATA);
    }

    #[test]
    fn a_reset_forgets_every_resource_and_keeps_the_screen() {
        let mut driver = Driver::new();
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        driver.flush(1, SCREEN);
        driver.set(STATUS, 0);
        driver.published = [0; 2];
        driver.start();
        assert_eq!(driver.device.screen(), Some(&screen_of(pattern)[..]));
        assert_eq!(driver.flush(1, [0, 0, 1, 1]), ERR_INVALID_RESOURCE_ID);
        for id in 1..=MAX_RESOURCES as u32 {
            assert_eq!(driver.create(id, 1, 1), OK_NODATA);
        }
    }

    #[test]
    fn the_cursor_s_queue_is_handed_back_unanswered() {
        let mut driver = Driver::new();
        let request = command(0x0300, 0, &[0; 32]);
        driver.memory.write(COMMAND, &request).unwrap();
        let len = driver.chain(1, &[(COMMAND, request.len() as u32, false)]);
        assert_eq!(len, 0);
        assert_eq!(driver.device.screen(), None);
    }

    #[test]
    fn nothing_is_served_before_the_driver_is_ready() {
        let mut driver = Driver::new();
        driver.set(STATUS, 0);
        driver
            .memory
            .write(COMMAND, &command(GET_DISPLAY_INFO, 0, &[]))
            .unwrap();
        driver
            .memory
            .write(available(0) + 2, &1_u16.to_le_bytes())
            .unwrap();
        assert!(!driver.set(QUEUE_NOTIFY, 0));
    }

    /// A file that holds a shared screen, its device, and the window's end
    /// of the stream.
    fn shared(name: &str) -> (File, Driver, UnixStream) {
        let path = std::env::temp_dir().join(format!("ap-gpu-{name}-{}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        file.set_len(SHARED_BYTES as u64).unwrap();
        let (vmm, window) = UnixStream::pair().unwrap();
        let driver = Driver::with(Gpu::sharing(Shared::new(&file, vmm).unwrap()));
        (file, driver, window)
    }

    /// The rectangles the window's end has been told of, as left, top,
    /// width, and height, without waiting for more.
    fn told(window: &mut UnixStream) -> Vec<[u32; 4]> {
        window.set_nonblocking(true).unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match std::io::Read::read(window, &mut buffer) {
                Ok(0) => break,
                Ok(read) => bytes.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(bytes.len() % DAMAGE, 0);
        (bytes.as_chunks::<DAMAGE>().0.iter())
            .map(|message| std::array::from_fn(|at| u32_at(message, at * 4)))
            .collect()
    }

    fn file_bytes(file: &File) -> Vec<u8> {
        let mut bytes = vec![0; SHARED_BYTES];
        std::os::unix::fs::FileExt::read_exact_at(file, &mut bytes, 0).unwrap();
        bytes
    }

    #[test]
    fn a_shared_screen_gets_each_flush_and_hears_which_part_changed() {
        let (file, mut driver, mut window) = shared("flush");
        driver.shown(1);
        driver.draw(pattern);
        assert_eq!(driver.transfer(1, SCREEN, 0), OK_NODATA);
        assert!(told(&mut window).is_empty(), "nothing before the flush");
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        let xrgb: Vec<u8> = (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| pattern(x, y)))
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(file_bytes(&file), xrgb);
        assert_eq!(told(&mut window), [SCREEN]);
        assert_eq!(driver.flush(1, [10, 20, 30, 40]), OK_NODATA);
        assert_eq!(told(&mut window), [[10, 20, 30, 40]]);

        // The scanout shows the resource from (100, 50) on, so a flush is
        // told in the screen's places, and only where the screen shows it.
        let shown = [100, 50, WIDTH - 100, HEIGHT - 50];
        assert_eq!(driver.set_scanout(0, 1, shown), OK_NODATA);
        assert_eq!(driver.flush(1, [0, 0, 50, 50]), OK_NODATA);
        assert_eq!(driver.flush(1, [90, 40, 20, 20]), OK_NODATA);
        assert_eq!(driver.flush(1, [1200, 700, 80, 100]), OK_NODATA);
        assert_eq!(told(&mut window), [[0, 0, 10, 10], [1100, 650, 80, 100]]);
    }

    #[test]
    fn what_the_stream_can_t_take_waits_merged_for_the_next_flush() {
        let (_file, mut driver, mut window) = shared("full");
        driver.shown(1);
        // The window reads nothing, until the stream is full.
        let full = driver.device.shared.as_mut().unwrap();
        let mut filled = 0;
        while full.damage.write(&[0]).is_ok() {
            filled += 1;
        }
        assert_eq!(driver.flush(1, [1, 1, 1, 1]), OK_NODATA);
        assert_eq!(driver.flush(1, [10, 10, 10, 10]), OK_NODATA);
        let mut junk = vec![0; filled];
        std::io::Read::read_exact(&mut window, &mut junk).unwrap();
        assert_eq!(driver.flush(1, [30, 5, 10, 10]), OK_NODATA);
        assert_eq!(told(&mut window), [[1, 1, 1, 1], [10, 5, 30, 15]]);
    }

    #[test]
    fn a_window_that_is_gone_changes_nothing_for_the_guest() {
        let (file, mut driver, window) = shared("gone");
        drop(window);
        driver.shown(1);
        driver.draw(pattern);
        driver.transfer(1, SCREEN, 0);
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.flush(1, SCREEN), OK_NODATA);
        assert_eq!(driver.device.screen(), Some(&screen_of(pattern)[..]));
        assert_eq!(file_bytes(&file)[4..8], pattern(1, 0).to_le_bytes());
    }

    #[test]
    fn a_file_too_small_for_the_screen_is_refused() {
        let (file, _, _) = shared("small");
        file.set_len(SHARED_BYTES as u64 - 1).unwrap();
        let (vmm, _window) = UnixStream::pair().unwrap();
        let error = Shared::new(&file, vmm).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn motion_hints_validate_strictly_and_flow_through_shared_mailbox() {
        let path = std::env::temp_dir().join(format!("ap-gpu-hints-{}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        file.set_len((SHARED_BYTES + SHARED_HINTS_BYTES) as u64)
            .unwrap();
        let (vmm, mut window) = UnixStream::pair().unwrap();
        let mut driver = Driver::with(Gpu::sharing(Shared::new(&file, vmm).unwrap()));
        driver.shown(1);

        // Attach a small 1-row hint resource (id = 2) at a separate backing address.
        let hint_w = (MOTION_HINT_BUFFER_BYTES / 4) as u32;
        let hint_backing = BACKING + 0x50_0000;
        assert_eq!(driver.create(2, hint_w, 1), OK_NODATA);
        assert_eq!(driver.attach(2, &[(hint_backing, 4096)]), OK_NODATA);

        let good = MotionHint {
            x: 100,
            y: 120,
            width: 300,
            height: 200,
            dx: 24,
            dy: -16,
        };
        let mut buf = vec![0u8; MOTION_HINT_BUFFER_BYTES];
        encode_motion_hints(&[good], &mut buf);
        driver.memory.write(hint_backing, &buf).unwrap();
        assert_eq!(driver.transfer(2, [0, 0, hint_w, 1], 0), OK_NODATA);
        assert_eq!(driver.flush(1, [100, 120, 300, 200]), OK_NODATA);
        assert_eq!(told(&mut window), [[100, 120, 300, 200]]);

        // Read the shared mailbox page as the host recorder does.
        #[repr(C, align(4))]
        struct AlignedPage([u8; SHARED_HINTS_BYTES]);
        let mut page = AlignedPage([0u8; SHARED_HINTS_BYTES]);
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut page.0, SHARED_BYTES as u64).unwrap();
        let mut last_seq = 0;
        assert_eq!(read_shared_hints(&page.0, &mut last_seq), Some(vec![good]));
        assert_eq!(read_shared_hints(&page.0, &mut last_seq), None);

        // A subsequent flush with no new hints clears the mailbox (empty vec, new seq).
        assert_eq!(driver.flush(1, [0, 0, 16, 16]), OK_NODATA);
        assert_eq!(told(&mut window), [[0, 0, 16, 16]]);
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut page.0, SHARED_BYTES as u64).unwrap();
        assert_eq!(read_shared_hints(&page.0, &mut last_seq), Some(Vec::new()));

        // Malformed / out-of-bounds / overflow hints from an untrusted guest are filtered out.
        let mut raw = vec![0u8; MOTION_HINT_BUFFER_BYTES];
        raw[..8].copy_from_slice(&MOTION_HINT_MAGIC);
        raw[8..12].copy_from_slice(&3_u32.to_le_bytes());
        let bad_hints = [
            // Overflowing width.
            [u32::MAX, 0, 100, 100, 10, 0],
            // Zero delta.
            [10, 10, 50, 50, 0, 0],
            // Delta larger than screen.
            [10, 10, 50, 50, WIDTH, 0],
        ];
        for (idx, fields) in bad_hints.iter().enumerate() {
            let off = MOTION_HINT_HEADER + idx * MOTION_HINT_SIZE;
            for (i, &w) in fields.iter().enumerate() {
                raw[off + i * 4..off + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        assert_eq!(decode_motion_hints(&raw), Some(Vec::new()));
        // Count past MAX_MOTION_HINTS is rejected.
        raw[8..12].copy_from_slice(&((MAX_MOTION_HINTS as u32) + 1).to_le_bytes());
        assert_eq!(decode_motion_hints(&raw), None);
    }
}
