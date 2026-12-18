//! Shared AV1 oracle helpers (`nanocodec`, `dav1d`, `ffmpeg`) for integration tests.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use av1::{Frame, SUPERBLOCK_SIZE};
use nanocodec::PlaneIndex;
use nanocodec::av1::Decoder as NanocodecDecoder;

static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// The stack a test gives the encoder: an eighth of the 2 MiB that a test's
/// thread has by default. A test that runs on it proves that the encoder's own
/// stack use fits, for that test's frames and motion hints.
const ENCODER_STACK: usize = 256 * 1024;

/// The stack that `nanocodec`'s decoder gets. On its AVX2 path, which it takes
/// on a CPU without its whole AVX-512 set, its debug build takes more than the
/// 2 MiB that a test's thread has by default. Its largest frame there, the
/// 64x64 inverse transform's, is 7 MiB.
const NANOCODEC_STACK: usize = 16 * 1024 * 1024;

/// Runs `f` on a thread of its own with `ENCODER_STACK`, and passes on its
/// panic.
#[allow(dead_code, reason = "used by inter and keyframe integration tests")]
pub fn on_encoder_stack(f: impl FnOnce() + Send) {
    on_stack("encoder", ENCODER_STACK, f);
}

/// Runs `f` on a thread of its own, called `name`, with a stack of `size`
/// bytes, and passes on its panic.
fn on_stack(name: &str, size: usize, f: impl FnOnce() + Send) {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(size)
            .spawn_scoped(scope, f)
            .unwrap();
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    });
}

/// Set one XRGB8888 pixel `(r, g, b)` at `(x, y)` in `[B, G, R, X]` order.
#[inline]
pub fn set_xrgb(buf: &mut [u8], width: usize, x: usize, y: usize, r: u8, g: u8, b: u8) {
    let off = (y * width + x) * 4;
    buf[off] = b;
    buf[off + 1] = g;
    buf[off + 2] = r;
    buf[off + 3] = 0;
}

/// Draw a synthetic desktop XRGB8888 framebuffer with top bar, wallpaper
/// gradient, window chrome, crisp 1px borders, and terminal text lines scrolled
/// by `scroll_lines`, plus optional blinking cursor and floating window.
pub fn render_desktop_xrgb(
    width: usize,
    height: usize,
    scroll_lines: usize,
    cursor_on: bool,
    window_pos: Option<(usize, usize)>,
) -> Vec<u8> {
    let mut buf = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = if y < 32 {
                (30, 34, (44 + (x * 40 / width.max(1))) as u8)
            } else if (80..720).contains(&y) && (100..1180).contains(&x) {
                if y < 112 {
                    (46, 52, 64)
                } else if y == 112 || x == 100 || x == 1179 || y == 719 {
                    (136, 192, 208)
                } else if (160..660).contains(&y) && (140..1140).contains(&x) {
                    let row = (y - 160) % 16;
                    let col = (x - 140) % 8;
                    let line = (y - 160) / 16 + scroll_lines;
                    let ch = (x - 140) / 8;
                    let ink = (2..12).contains(&row)
                        && (1..7).contains(&col)
                        && (line * 31 + ch * 17 + row * 7 + col * 13).is_multiple_of(5);
                    if ink {
                        match line % 3 {
                            0 => (236, 239, 244),
                            1 => (163, 190, 140),
                            _ => (136, 192, 208),
                        }
                    } else {
                        (24, 28, 36)
                    }
                } else {
                    (36, 40, 50)
                }
            } else if y >= 768 {
                let grad = ((x * 255) / width.max(1)) as u8;
                (grad, 255 - grad, 180)
            } else {
                let r = (20 + (x * 60 / width.max(1))) as u8;
                let g = (35 + (y * 80 / height.max(1))) as u8;
                let b = (70 + ((x + y) * 90 / (width + height).max(1))) as u8;
                (r, g, b)
            };
            set_xrgb(&mut buf, width, x, y, r, g, b);
        }
    }

    if cursor_on && width >= 220 && height >= 220 {
        for y in 200..218 {
            for x in 200..210 {
                set_xrgb(&mut buf, width, x, y, 235, 203, 139);
            }
        }
    }

    if let Some((wx, wy)) = window_pos {
        let ww = 240usize;
        let wh = 160usize;
        for dy in 0..wh {
            let y = wy + dy;
            if y >= height {
                break;
            }
            for dx in 0..ww {
                let x = wx + dx;
                if x >= width {
                    break;
                }
                let (r, g, b) = if dy < 2 || dx < 2 || dy >= wh - 2 || dx >= ww - 2 {
                    (191, 97, 106)
                } else if dy < 26 {
                    (59, 66, 82)
                } else {
                    let row = (dy - 26) % 12;
                    let col = (dx - 2) % 6;
                    let ink = (2..9).contains(&row)
                        && (1..5).contains(&col)
                        && (dy / 12 * 13 + dx / 6 * 7 + row + col).is_multiple_of(3);
                    if ink { (248, 248, 242) } else { (40, 42, 54) }
                };
                set_xrgb(&mut buf, width, x, y, r, g, b);
            }
        }
    }

    buf
}

/// The visible I420 samples of `frames`, one after another, as a decoder
/// writes raw YUV.
pub fn flatten_all_visible_i420<'a>(frames: impl IntoIterator<Item = &'a Frame>) -> Vec<u8> {
    frames.into_iter().flat_map(flatten_visible_i420).collect()
}

pub fn flatten_visible_i420(frame: &Frame) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.width() * frame.height() * 3 / 2);
    for r in 0..frame.height() {
        out.extend_from_slice(frame.y_row(r));
    }
    for r in 0..frame.height() / 2 {
        out.extend_from_slice(frame.u_row(r));
    }
    for r in 0..frame.height() / 2 {
        out.extend_from_slice(frame.v_row(r));
    }
    out
}

/// Wrap one or more AV1 temporal units into an IVF container.
fn wrap_ivf_sequence(width: u32, height: u32, frames: &[&[u8]]) -> Vec<u8> {
    let total_payload: usize = frames.iter().map(|f| 12 + f.len()).sum();
    let mut out = Vec::with_capacity(32 + total_payload);
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes()); // version
    out.extend_from_slice(&32u16.to_le_bytes()); // header size
    out.extend_from_slice(b"AV01");
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.extend_from_slice(&30u32.to_le_bytes()); // timebase den
    out.extend_from_slice(&1u32.to_le_bytes()); // timebase num
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for (pts, frame) in frames.iter().enumerate() {
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(&(pts as u64).to_le_bytes());
        out.extend_from_slice(frame);
    }
    out
}

/// Mark all 64x64 superblocks intersecting pixel rectangle `[x, x+w) x [y, y+h)`.
#[allow(dead_code, reason = "used by inter and webm integration tests")]
pub fn mark_dirty_rect(
    mask: &mut [u64],
    frame_w: usize,
    frame_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) {
    if w == 0 || h == 0 {
        return;
    }
    let sb_cols = frame_w.div_ceil(SUPERBLOCK_SIZE);
    let x1 = (x + w).min(frame_w);
    let y1 = (y + h).min(frame_h);
    if x >= x1 || y >= y1 {
        return;
    }
    let c0 = x / SUPERBLOCK_SIZE;
    let c1 = (x1 - 1) / SUPERBLOCK_SIZE;
    let r0 = y / SUPERBLOCK_SIZE;
    let r1 = (y1 - 1) / SUPERBLOCK_SIZE;
    for sr in r0..=r1 {
        for sc in c0..=c1 {
            let idx = sr * sb_cols + sc;
            mask[idx / 64] |= 1u64 << (idx % 64);
        }
    }
}

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("av1-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Decode a sequence of AV1 temporal units through `nanocodec::av1::Decoder`,
/// `dav1d`, and `ffmpeg`, asserting bit-exact match with `expected_recons` on
/// every visible Y, U, and V sample of every frame.
pub fn assert_sequence_matches_decoders(
    width: u32,
    height: u32,
    bitstreams: &[&[u8]],
    expected_recons: &[&Frame],
    label: &str,
) {
    assert_eq!(bitstreams.len(), expected_recons.len());

    // 1. Sequential decode in `nanocodec::av1::Decoder`, on a stack of its own.
    on_stack("nanocodec", NANOCODEC_STACK, || {
        let mut dec = NanocodecDecoder::new();
        for (idx, (bs, recon)) in bitstreams.iter().zip(expected_recons).enumerate() {
            let pic = dec
                .decode(bs)
                .unwrap_or_else(|e| panic!("{label} frame {idx}: nanocodec decode failed: {e:?}"));
            let y_view = pic.plane(PlaneIndex::Y).view();
            for r in 0..recon.height() {
                assert_eq!(
                    &y_view.row(r)[..recon.width()],
                    recon.y_row(r),
                    "{label} frame {idx}: Y row {r} mismatch against nanocodec"
                );
            }
            let u_view = pic.plane(PlaneIndex::U).view();
            for r in 0..recon.height() / 2 {
                assert_eq!(
                    &u_view.row(r)[..recon.width() / 2],
                    recon.u_row(r),
                    "{label} frame {idx}: U row {r} mismatch against nanocodec"
                );
            }
            let v_view = pic.plane(PlaneIndex::V).view();
            for r in 0..recon.height() / 2 {
                assert_eq!(
                    &v_view.row(r)[..recon.width() / 2],
                    recon.v_row(r),
                    "{label} frame {idx}: V row {r} mismatch against nanocodec"
                );
            }
        }
    });

    // 2. IVF decode in `dav1d` and `ffmpeg`.
    let dir = TempDir::new(label);
    let ivf = wrap_ivf_sequence(width, height, bitstreams);
    let ivf_path = dir.path("seq.ivf");
    fs::write(&ivf_path, &ivf).unwrap();

    let expected_all = flatten_all_visible_i420(expected_recons.iter().copied());

    let yuv_path = dir.path("dav1d.yuv");
    let output = Command::new("dav1d")
        .args([
            "-i",
            ivf_path.to_str().unwrap(),
            "-o",
            yuv_path.to_str().unwrap(),
            "--muxer",
            "yuv",
            "-q",
        ])
        .output()
        .expect("dav1d, which decodes the stream");
    assert!(
        output.status.success(),
        "{label}: dav1d failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let decoded = fs::read(&yuv_path).unwrap();
    assert_eq!(
        decoded.len(),
        expected_all.len(),
        "{label}: dav1d output length mismatch"
    );
    assert_eq!(
        decoded, expected_all,
        "{label}: dav1d decoded frames differ from encoder reconstruction"
    );

    let yuv_path = dir.path("ffmpeg.yuv");
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-i",
            ivf_path.to_str().unwrap(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            yuv_path.to_str().unwrap(),
        ])
        .output()
        .expect("ffmpeg, which decodes the stream");
    assert!(
        output.status.success(),
        "{label}: ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let decoded = fs::read(&yuv_path).unwrap();
    assert_eq!(
        decoded.len(),
        expected_all.len(),
        "{label}: ffmpeg output length mismatch"
    );
    assert_eq!(
        decoded, expected_all,
        "{label}: ffmpeg decoded frames differ from encoder reconstruction"
    );
}

/// Convenience wrapper for single-frame verification.
#[allow(dead_code, reason = "used by keyframe integration tests")]
pub fn assert_frame_matches_decoders(bitstream: &[u8], recon: &Frame, label: &str) {
    assert_sequence_matches_decoders(
        recon.width() as u32,
        recon.height() as u32,
        &[bitstream],
        &[recon],
        label,
    );
}
