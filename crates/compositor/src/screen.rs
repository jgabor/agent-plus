//! The guest's screen: one dumb buffer on the display's one scanout, set up
//! and flushed with DRM's requests, as a program with no libdrm makes them.
//! It needs only `libc`, so `t1`'s static guest probe builds it too.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{mem, ptr, slice};

/// The screen's width and height, in pixels.
pub const SIZE: (i32, i32) = (1280, 800);
/// The most rectangles one flush takes: the kernel's
/// `DRM_MODE_FB_DIRTY_MAX_CLIPS`.
pub const MAX_CLIPS: usize = 256;
/// Width (in 32-bit pixels) of the 1-row off-scanout dumb buffer used to
/// forward optional motion hints (`100 * 4 = 400` bytes).
const HINT_BUFFER_WIDTH: u32 = 100;

const CONNECTED: u32 = 1;
const MODE_TYPE_PREFERRED: u32 = 1 << 3;

/// A rectangle of the screen, from its top left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// The whole screen.
    pub const SCREEN: Self = Self {
        x: 0,
        y: 0,
        width: SIZE.0,
        height: SIZE.1,
    };
}

/// A tiny off-scanout dumb buffer mapped for forwarding optional hint bytes
/// over `DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST`.
#[allow(
    dead_code,
    reason = "t1's guest probe includes screen.rs without sending hints"
)]
struct HintBuffer {
    handle: u32,
    pixels: *mut u8,
    len: usize,
    width: u32,
}

/// A dumb buffer that the display shows, mapped into this process.
pub struct Screen {
    card: File,
    framebuffer: u32,
    pixels: *mut u8,
    len: usize,
    stride: i32,
    hints: Option<HintBuffer>,
}

impl Screen {
    /// Opens the DRM device at `card`, and shows a black buffer of [`SIZE`]
    /// on its first connector, which must be connected, and prefer that
    /// size.
    pub fn open(card: &Path) -> io::Result<Self> {
        let card = OpenOptions::new().read(true).write(true).open(card)?;
        let mut resources = CardResources::default();
        request(&card, 0xa0, "resources", &mut resources)?;
        let mut crtcs = vec![0_u32; resources.count_crtcs as usize];
        let mut connectors = vec![0_u32; resources.count_connectors as usize];
        let mut resources = CardResources {
            crtcs: crtcs.as_mut_ptr() as u64,
            connectors: connectors.as_mut_ptr() as u64,
            count_crtcs: count(&crtcs),
            count_connectors: count(&connectors),
            ..CardResources::default()
        };
        request(&card, 0xa0, "resources", &mut resources)?;
        let (Some(&crtc), Some(&connector)) = (crtcs.first(), connectors.first()) else {
            return Err(io::Error::other("the display has no CRTC or no connector"));
        };

        // Asking with no room for modes makes the kernel probe them.
        let mut probed = Connector {
            id: connector,
            ..Connector::default()
        };
        request(&card, 0xa7, "connector", &mut probed)?;
        let mut modes = vec![ModeInfo::default(); probed.count_modes as usize];
        let mut probed = Connector {
            id: connector,
            modes: modes.as_mut_ptr() as u64,
            count_modes: count(&modes),
            ..Connector::default()
        };
        request(&card, 0xa7, "connector", &mut probed)?;
        if probed.connection != CONNECTED {
            return Err(io::Error::other(format!(
                "the connector's state is {}",
                probed.connection
            )));
        }
        let Some(&mode) = modes
            .iter()
            .find(|mode| mode.kind & MODE_TYPE_PREFERRED != 0)
        else {
            return Err(io::Error::other("the connector prefers no mode"));
        };
        let preferred = (i32::from(mode.horizontal[0]), i32::from(mode.vertical[0]));
        if preferred != SIZE {
            return Err(io::Error::other(format!(
                "the connector prefers {} by {}, not 1280 by 800",
                preferred.0, preferred.1
            )));
        }

        let (width, height) = (SIZE.0.unsigned_abs(), SIZE.1.unsigned_abs());
        let mut dumb = CreateDumb {
            width,
            height,
            bpp: 32,
            ..CreateDumb::default()
        };
        request(&card, 0xb2, "create dumb", &mut dumb)?;
        let mut framebuffer = Framebuffer {
            width,
            height,
            pitch: dumb.pitch,
            bpp: 32,
            depth: 24,
            handle: dumb.handle,
            ..Framebuffer::default()
        };
        request(&card, 0xae, "add framebuffer", &mut framebuffer)?;
        let mut map = MapDumb {
            handle: dumb.handle,
            ..MapDumb::default()
        };
        request(&card, 0xb3, "map dumb", &mut map)?;
        let len = usize::try_from(dumb.size).map_err(io::Error::other)?;
        let stride = i32::try_from(dumb.pitch).map_err(io::Error::other)?;
        if stride < SIZE.0 * 4 || len < dumb.pitch as usize * height as usize {
            return Err(io::Error::other(format!(
                "the buffer's pitch is {stride}, and its size {len}"
            )));
        }
        let offset = libc::off_t::try_from(map.offset).map_err(io::Error::other)?;
        // SAFETY: a new shared mapping of the buffer, which replaces nothing.
        let pixels = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                card.as_raw_fd(),
                offset,
            )
        };
        if pixels == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let hints = open_hint_buffer(&card);
        let mut screen = Self {
            card,
            framebuffer: framebuffer.id,
            pixels: pixels.cast(),
            len,
            stride,
            hints,
        };
        let mut set = Crtc {
            connectors: ptr::from_ref(&connector) as u64,
            count_connectors: 1,
            id: crtc,
            framebuffer: screen.framebuffer,
            mode_valid: 1,
            mode,
            ..Crtc::default()
        };
        request(&screen.card, 0xa2, "set CRTC", &mut set)?;
        // Zero is black.
        screen.pixels().fill(0);
        Ok(screen)
    }

    /// The buffer's pixels, as XRGB8888, in rows [`Self::stride`] bytes
    /// apart.
    pub fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is `len` bytes, readable and writable, and
        // lives as long as `self`, which this borrows mutably.
        unsafe { slice::from_raw_parts_mut(self.pixels, self.len) }
    }

    pub fn stride(&self) -> i32 {
        self.stride
    }

    /// Best-effort transfers optional hint bytes to the host GPU before the
    /// next [`Self::flush`]. Errors are ignored because hints are advisory.
    #[allow(
        dead_code,
        reason = "t1's guest probe includes screen.rs without sending hints"
    )]
    pub fn send_hint_bytes(&mut self, bytes: &[u8]) {
        let Some(hints) = &self.hints else {
            return;
        };
        let copy_len = bytes.len().min(hints.len);
        if copy_len == 0 {
            return;
        }
        // SAFETY: `hints.pixels` is mapped for `hints.len` readable and
        // writable bytes for as long as `self` lives, and `&mut self` grants
        // exclusive access.
        let dst = unsafe { slice::from_raw_parts_mut(hints.pixels, hints.len) };
        dst[..copy_len].copy_from_slice(&bytes[..copy_len]);
        let mut transfer = VirtgpuTransferToHost {
            bo_handle: hints.handle,
            box_: VirtgpuBox {
                x: 0,
                y: 0,
                z: 0,
                w: hints.width,
                h: 1,
                d: 1,
            },
            level: 0,
            offset: 0,
            stride: 0,
            layer_stride: 0,
        };
        // `DRM_COMMAND_BASE (0x40) + DRM_VIRTGPU_TRANSFER_TO_HOST (0x07)`.
        let _ = request(&self.card, 0x47, "transfer hint buffer", &mut transfer);
    }

    /// Shows what was drawn inside `rects`, and nothing else, or the whole
    /// screen if there are more than [`MAX_CLIPS`] of them.
    pub fn flush(&self, rects: &[Rect]) -> io::Result<()> {
        let mut clips = clips(rects);
        if clips.is_empty() {
            return Ok(());
        }
        let mut dirty = DirtyFramebuffer {
            framebuffer: self.framebuffer,
            count_clips: count(&clips),
            clips: clips.as_mut_ptr() as u64,
            ..DirtyFramebuffer::default()
        };
        request(&self.card, 0xb1, "dirty framebuffer", &mut dirty)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(hints) = self.hints.take() {
            // SAFETY: `hints.pixels` is the mapping `open_hint_buffer` made,
            // `hints.len` bytes long, and nothing borrows it once `self` goes.
            unsafe { libc::munmap(hints.pixels.cast(), hints.len) };
        }
        // SAFETY: `pixels` is the mapping `open` made, `len` bytes long, and
        // nothing borrows it once `self` goes.
        unsafe { libc::munmap(self.pixels.cast(), self.len) };
    }
}

/// Best-effort creates and maps a 1-row off-scanout dumb buffer for motion
/// hint transfers. Returns `None` if any ioctl fails.
fn open_hint_buffer(card: &File) -> Option<HintBuffer> {
    let mut dumb = CreateDumb {
        width: HINT_BUFFER_WIDTH,
        height: 1,
        bpp: 32,
        ..CreateDumb::default()
    };
    request(card, 0xb2, "create hint dumb", &mut dumb).ok()?;
    let mut map = MapDumb {
        handle: dumb.handle,
        ..MapDumb::default()
    };
    request(card, 0xb3, "map hint dumb", &mut map).ok()?;
    let len = usize::try_from(dumb.size).ok()?;
    if len < (HINT_BUFFER_WIDTH as usize) * 4 {
        return None;
    }
    let offset = libc::off_t::try_from(map.offset).ok()?;
    // SAFETY: a new shared mapping of the hint buffer, which replaces nothing.
    let pixels = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            card.as_raw_fd(),
            offset,
        )
    };
    if pixels == libc::MAP_FAILED {
        return None;
    }
    Some(HintBuffer {
        handle: dumb.handle,
        pixels: pixels.cast(),
        len,
        width: HINT_BUFFER_WIDTH,
    })
}

/// The parts of the screen that `rects` cover, as one flush takes them.
fn clips(rects: &[Rect]) -> Vec<ClipRect> {
    let clips: Vec<ClipRect> = rects.iter().filter_map(|rect| clip(*rect)).collect();
    if clips.len() > MAX_CLIPS {
        return clip(Rect::SCREEN).into_iter().collect();
    }
    clips
}

/// `rect`'s part of the screen, as DRM takes it, or `None` if it has none.
fn clip(rect: Rect) -> Option<ClipRect> {
    let edge = |start: i32, length: i32, end: i32| {
        let from = start.clamp(0, end);
        let to = start.saturating_add(length).clamp(from, end);
        Some((u16::try_from(from).ok()?, u16::try_from(to).ok()?)).filter(|(from, to)| from < to)
    };
    let (x1, x2) = edge(rect.x, rect.width, SIZE.0)?;
    let (y1, y2) = edge(rect.y, rect.height, SIZE.1)?;
    Some(ClipRect { x1, y1, x2, y2 })
}

fn count<T>(items: &[T]) -> u32 {
    u32::try_from(items.len()).unwrap_or(u32::MAX)
}

/// DRM's `_IOWR('d', number, T)`.
const fn read_write<T>(number: u64) -> u64 {
    3 << 30 | (mem::size_of::<T>() as u64) << 16 | 0x64 << 8 | number
}

/// Runs a DRM request that reads and writes `argument`.
fn request<T>(card: &File, number: u64, name: &str, argument: &mut T) -> io::Result<()> {
    // SAFETY: each request's number names `T`'s layout, and its size is in
    // the number, so the kernel touches only `argument`, and the arrays its
    // pointers name, which the caller sized from the counts.
    let result = unsafe {
        libc::ioctl(
            card.as_raw_fd(),
            // glibc takes the request as an unsigned long, and musl as an
            // int, which keeps the same 32 bits.
            read_write::<T>(number) as _,
            ptr::from_mut(argument),
        )
    };
    match result {
        0 => Ok(()),
        _ => {
            let error = io::Error::last_os_error();
            Err(io::Error::new(error.kind(), format!("{name}: {error}")))
        }
    }
}

/// `struct drm_mode_card_res`
#[repr(C)]
#[derive(Default)]
struct CardResources {
    framebuffers: u64,
    crtcs: u64,
    connectors: u64,
    encoders: u64,
    count_framebuffers: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    limits: [u32; 4],
}

/// `struct drm_mode_modeinfo`
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ModeInfo {
    clock: u32,
    horizontal: [u16; 5],
    vertical: [u16; 5],
    refresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

/// `struct drm_mode_get_connector`
#[repr(C)]
#[derive(Default)]
struct Connector {
    encoders: u64,
    modes: u64,
    properties: u64,
    values: u64,
    count_modes: u32,
    count_properties: u32,
    count_encoders: u32,
    encoder: u32,
    id: u32,
    kind: u32,
    kind_id: u32,
    connection: u32,
    size: [u32; 2],
    subpixel: u32,
    pad: u32,
}

/// `struct drm_mode_create_dumb`
#[repr(C)]
#[derive(Default)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

/// `struct drm_mode_fb_cmd`
#[repr(C)]
#[derive(Default)]
struct Framebuffer {
    id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

/// `struct drm_mode_map_dumb`
#[repr(C)]
#[derive(Default)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

/// `struct drm_mode_crtc`
#[repr(C)]
#[derive(Default)]
struct Crtc {
    connectors: u64,
    count_connectors: u32,
    id: u32,
    framebuffer: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

/// `struct drm_mode_fb_dirty_cmd`
#[repr(C)]
#[derive(Default)]
struct DirtyFramebuffer {
    framebuffer: u32,
    flags: u32,
    color: u32,
    count_clips: u32,
    clips: u64,
}

/// `struct drm_clip_rect`
#[repr(C)]
struct ClipRect {
    x1: u16,
    y1: u16,
    x2: u16,
    y2: u16,
}

/// `struct drm_virtgpu_3d_box`
#[repr(C)]
#[derive(Default)]
#[allow(
    dead_code,
    reason = "t1's guest probe includes screen.rs without sending hints"
)]
struct VirtgpuBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

/// `struct drm_virtgpu_3d_transfer_to_host`
#[repr(C)]
#[derive(Default)]
#[allow(
    dead_code,
    reason = "t1's guest probe includes screen.rs without sending hints"
)]
struct VirtgpuTransferToHost {
    bo_handle: u32,
    box_: VirtgpuBox,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flush_clips_each_rect_to_the_screen_and_drops_the_empty_ones() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let edges = |rect| clip(rect).map(|c: ClipRect| [c.x1, c.y1, c.x2, c.y2]);
        assert_eq!(edges(rect(-5, 10, 20, 30)), Some([0, 10, 15, 40]));
        assert_eq!(edges(rect(1270, 790, 50, 50)), Some([1270, 790, 1280, 800]));
        assert_eq!(edges(rect(i32::MAX, 0, i32::MAX, 1)), None);
        assert_eq!(edges(rect(0, 0, 0, 10)), None);
        assert_eq!(edges(rect(10, 10, -5, 5)), None);
    }

    #[test]
    fn a_flush_of_more_rects_than_drm_takes_flushes_the_whole_screen() {
        let pixels = |count| -> Vec<Rect> {
            (0..count)
                .map(|x| Rect {
                    x,
                    y: 0,
                    width: 1,
                    height: 1,
                })
                .collect()
        };
        assert_eq!(clips(&pixels(256)).len(), 256);
        let whole: Vec<[u16; 4]> = clips(&pixels(257))
            .iter()
            .map(|c| [c.x1, c.y1, c.x2, c.y2])
            .collect();
        assert_eq!(whole, [[0, 0, 1280, 800]]);
    }
}
