//! Single-tile AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks) keyframe and
//! damage-driven inter encoder with screen-content palette mode and bit-exact
//! internal `LAST_FRAME` reconstruction.

use crate::cdf::FrameCdfs;
use crate::coeff::{PlaneType, find_eob, write_txb};
use crate::intra::{IntraEdges, IntraMode};
use crate::motion::{
    DecodedUnits, MAX_MV_PIXELS, MotionGrid, Mv, MvStack, predict_inter_plane, write_mv_diff,
};
use crate::obu::{
    FrameHeaderParams, FrameKind, write_frame_obu, write_sequence_header, write_temporal_delimiter,
};
use crate::palette::{
    Palette, PaletteCandidate, PaletteState, find_palette_candidate, predict_palette,
    write_palette_tokens,
};
use crate::quant::{AC_QLOOKUP, DC_QLOOKUP, dequantize, quantize};
use crate::range::RangeEncoder;
use crate::tables::INTRA_MODE_CONTEXT;
use crate::transform::{TxSize, forward_dct, forward_wht4x4, inverse_dct_add, inverse_wht4x4_add};

/// Default desktop screen width in pixels.
pub const DEFAULT_WIDTH: u32 = 1280;
/// Default desktop screen height in pixels.
pub const DEFAULT_HEIGHT: u32 = 800;
/// Superblock side length in luma pixels (64x64).
pub const SUPERBLOCK_SIZE: usize = 64;
/// Default quantization parameter (`base_q_idx`, 0 = lossless, 255 = coarsest).
pub const DEFAULT_BASE_Q_IDX: u8 = 48;
/// Crisp quantization parameter used for settle-quality inter frames.
pub const SETTLE_BASE_Q_IDX: u8 = 8;
/// Maximum number of motion hints considered per inter frame.
const MAX_HINTS: usize = 16;
/// Number of `u64` words in a 64x64 superblock dirty bitmask for 1280x800 (`20 * 13 = 260` SBs).
pub const DEFAULT_DIRTY_MASK_WORDS: usize = dirty_mask_words(DEFAULT_WIDTH, DEFAULT_HEIGHT);

/// An untrusted optimization hint describing a candidate integer-pixel
/// translation `(dx, dy)` for a destination rectangle `(x, y, width, height)`
/// relative to `LAST_FRAME`: destination pixel `(x, y)` came from reference
/// pixel `(x - dx, y - dy)`.
///
/// Hints are advisory only and validated strictly against `LAST_FRAME` before
/// any motion vector is emitted; out-of-bounds, overflowing, or inaccurate
/// hints are ignored safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionHint {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub dx: i32,
    pub dy: i32,
}

/// Sanitized, in-bounds motion hint with its AV1 motion vector (`(-dy, -dx)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidHint {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    mv: Mv,
}

impl ValidHint {
    #[inline]
    fn overlaps(&self, x: usize, y: usize, size: usize) -> bool {
        x < self.x1 && x + size > self.x0 && y < self.y1 && y + size > self.y0
    }
}

/// Sanitize untrusted guest motion hints against `(width, height)`.
fn sanitize_hints(hints: &[MotionHint], width: usize, height: usize) -> Vec<ValidHint> {
    let mut valid = Vec::new();
    let fw = width as i64;
    let fh = height as i64;
    for &hint in hints.iter().take(MAX_HINTS) {
        if hint.width == 0 || hint.height == 0 || (hint.dx == 0 && hint.dy == 0) {
            continue;
        }
        if hint.dx == i32::MIN || hint.dy == i32::MIN {
            continue;
        }
        let dx = i64::from(hint.dx);
        let dy = i64::from(hint.dy);
        if dx.abs() >= fw || dy.abs() >= fh {
            continue;
        }
        // AV1 MV points from current block to reference block: `ref = cur + mv`.
        let Some(mv) = Mv::from_pixels(-hint.dy, -hint.dx) else {
            continue;
        };
        let x0 = i64::from(hint.x).clamp(0, fw);
        let y0 = i64::from(hint.y).clamp(0, fh);
        let x1 = (i64::from(hint.x) + i64::from(hint.width)).clamp(x0, fw);
        let y1 = (i64::from(hint.y) + i64::from(hint.height)).clamp(y0, fh);
        if x1 - x0 < 8 || y1 - y0 < 8 {
            continue;
        }
        // Check that the shifted source region overlaps the frame by at least 8x8.
        let sx0 = (x0 - dx).max(0);
        let sy0 = (y0 - dy).max(0);
        let sx1 = (x1 - dx).min(fw);
        let sy1 = (y1 - dy).min(fh);
        if sx1 - sx0 < 8 || sy1 - sy0 < 8 {
            continue;
        }
        let cand = ValidHint {
            x0: x0 as usize,
            y0: y0 as usize,
            x1: x1 as usize,
            y1: y1 as usize,
            mv,
        };
        if !valid.contains(&cand) {
            valid.push(cand);
        }
    }
    valid
}

const MAX_DIM: u32 = 4096;
/// Maximum superblocks in one AV1 tile (`MAX_TILE_AREA = 4096 * 2304`, AV1 §5.9.15).
const MAX_TILE_AREA_SB: u64 = (4096 / 64) * (2304 / 64);

/// Number of `u64` words required to hold one dirty bit per 64x64 superblock
/// for a `width x height` frame.
pub const fn dirty_mask_words(width: u32, height: u32) -> usize {
    let sb_cols = (width as usize).div_ceil(SUPERBLOCK_SIZE);
    let sb_rows = (height as usize).div_ceil(SUPERBLOCK_SIZE);
    (sb_cols * sb_rows).div_ceil(64)
}

#[inline]
fn is_sb_dirty(dirty_mask: &[u64], sb_cols: usize, sb_col: usize, sb_row: usize) -> bool {
    let idx = sb_row * sb_cols + sb_col;
    ((dirty_mask[idx / 64] >> (idx % 64)) & 1) != 0
}

/// Errors returned by the AV1 encoder and frame constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Width or height is zero, odd, exceeds 4096 pixels, or exceeds one AV1 tile's area.
    InvalidDimensions { width: u32, height: u32 },
    /// Frame dimensions do not match the encoder's configured dimensions.
    FrameDimensionsMismatch {
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    /// Input pixel buffer length does not match the configured dimensions.
    InvalidBufferSize { expected: usize, actual: usize },
    /// Dirty superblock bitmask has fewer `u64` words than the configured frame requires.
    InvalidDirtyMaskSize {
        expected_words: usize,
        actual_words: usize,
    },
    /// Attempted to encode an inter frame before any keyframe established `LAST_FRAME`.
    MissingReferenceFrame,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => write!(
                f,
                "invalid AV1 frame dimensions {width}x{height} (must be even, in 2..={MAX_DIM}, and fit one tile)"
            ),
            Self::FrameDimensionsMismatch {
                expected_width,
                expected_height,
                actual_width,
                actual_height,
            } => write!(
                f,
                "frame dimensions {actual_width}x{actual_height} do not match encoder dimensions {expected_width}x{expected_height}"
            ),
            Self::InvalidBufferSize { expected, actual } => {
                write!(f, "expected {expected} bytes, got {actual}")
            }
            Self::InvalidDirtyMaskSize {
                expected_words,
                actual_words,
            } => write!(
                f,
                "expected at least {expected_words} dirty-mask u64 words, got {actual_words}"
            ),
            Self::MissingReferenceFrame => {
                write!(f, "cannot encode inter frame before encoding a keyframe")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Configuration for the AV1 encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    /// Base quantization index (`0..=255`; `0` enables lossless 4x4 WHT coding).
    pub base_q_idx: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            base_q_idx: DEFAULT_BASE_Q_IDX,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), Error> {
        let sb_cols = u64::from(self.width.div_ceil(SUPERBLOCK_SIZE as u32));
        let sb_rows = u64::from(self.height.div_ceil(SUPERBLOCK_SIZE as u32));
        if self.width == 0
            || self.height == 0
            || self.width > MAX_DIM
            || self.height > MAX_DIM
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || sb_cols * sb_rows > MAX_TILE_AREA_SB
        {
            return Err(Error::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        Ok(())
    }
}

/// An 8-bit 4:2:0 (I420) video frame with 8-pixel-aligned coded storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    width: usize,
    height: usize,
    coded_w: usize,
    coded_h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Frame {
    /// Allocate a zeroed I420 frame for `width x height`.
    pub fn new(width: u32, height: u32) -> Result<Self, Error> {
        Config {
            width,
            height,
            base_q_idx: 0,
        }
        .validate()?;
        let w = width as usize;
        let h = height as usize;
        let coded_w = 8 * w.div_ceil(8);
        let coded_h = 8 * h.div_ceil(8);
        let uv_w = coded_w / 2;
        let uv_h = coded_h / 2;
        Ok(Self {
            width: w,
            height: h,
            coded_w,
            coded_h,
            y: vec![0u8; coded_w * coded_h],
            u: vec![128u8; uv_w * uv_h],
            v: vec![128u8; uv_w * uv_h],
        })
    }

    /// Construct an I420 frame from tightly packed planar `y` (`w * h`), `u`
    /// (`(w/2) * (h/2)`), and `v` (`(w/2) * (h/2)`) slices.
    pub fn from_i420(
        width: u32,
        height: u32,
        y_src: &[u8],
        u_src: &[u8],
        v_src: &[u8],
    ) -> Result<Self, Error> {
        let mut frame = Self::new(width, height)?;
        let y_len = frame.width * frame.height;
        let uv_w = frame.width / 2;
        let uv_h = frame.height / 2;
        let uv_len = uv_w * uv_h;
        if y_src.len() != y_len {
            return Err(Error::InvalidBufferSize {
                expected: y_len,
                actual: y_src.len(),
            });
        }
        if u_src.len() != uv_len {
            return Err(Error::InvalidBufferSize {
                expected: uv_len,
                actual: u_src.len(),
            });
        }
        if v_src.len() != uv_len {
            return Err(Error::InvalidBufferSize {
                expected: uv_len,
                actual: v_src.len(),
            });
        }
        copy_and_pad_plane(
            y_src,
            frame.width,
            frame.height,
            &mut frame.y,
            frame.coded_w,
            frame.coded_h,
        );
        copy_and_pad_plane(
            u_src,
            uv_w,
            uv_h,
            &mut frame.u,
            frame.coded_w / 2,
            frame.coded_h / 2,
        );
        copy_and_pad_plane(
            v_src,
            uv_w,
            uv_h,
            &mut frame.v,
            frame.coded_w / 2,
            frame.coded_h / 2,
        );
        Ok(frame)
    }

    /// Convert a Wayland / virtio-gpu `xrgb8888` (`[B, G, R, X]` per pixel)
    /// framebuffer into an 8-bit full-range BT.709 I420 frame.
    pub fn from_xrgb8888(width: u32, height: u32, xrgb: &[u8]) -> Result<Self, Error> {
        let mut frame = Self::new(width, height)?;
        let expected = frame.width * frame.height * 4;
        if xrgb.len() != expected {
            return Err(Error::InvalidBufferSize {
                expected,
                actual: xrgb.len(),
            });
        }
        xrgb8888_to_i420_rect(
            xrgb,
            frame.width,
            frame.height,
            0,
            0,
            frame.width,
            frame.height,
            &mut frame,
        );
        Ok(frame)
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn y_stride(&self) -> usize {
        self.coded_w
    }

    pub fn uv_stride(&self) -> usize {
        self.coded_w / 2
    }

    pub fn y_plane(&self) -> &[u8] {
        &self.y
    }

    pub fn u_plane(&self) -> &[u8] {
        &self.u
    }

    pub fn v_plane(&self) -> &[u8] {
        &self.v
    }

    /// Visible row `row` of the Y plane (length `width()`).
    pub fn y_row(&self, row: usize) -> &[u8] {
        assert!(
            row < self.height,
            "Y row {row} out of bounds for height {}",
            self.height
        );
        let start = row * self.coded_w;
        &self.y[start..start + self.width]
    }

    /// Visible row `row` of the U plane (length `width() / 2`).
    pub fn u_row(&self, row: usize) -> &[u8] {
        assert!(
            row < self.height / 2,
            "U row {row} out of bounds for chroma height {}",
            self.height / 2
        );
        let stride = self.coded_w / 2;
        let start = row * stride;
        &self.u[start..start + self.width / 2]
    }

    /// Visible row `row` of the V plane (length `width() / 2`).
    pub fn v_row(&self, row: usize) -> &[u8] {
        assert!(
            row < self.height / 2,
            "V row {row} out of bounds for chroma height {}",
            self.height / 2
        );
        let stride = self.coded_w / 2;
        let start = row * stride;
        &self.v[start..start + self.width / 2]
    }

    fn copy_from(&mut self, other: &Self) {
        debug_assert_eq!(self.y.len(), other.y.len());
        debug_assert_eq!(self.u.len(), other.u.len());
        debug_assert_eq!(self.v.len(), other.v.len());
        self.y.copy_from_slice(&other.y);
        self.u.copy_from_slice(&other.u);
        self.v.copy_from_slice(&other.v);
    }
}

/// Replicate right and bottom edges of a plane from `src_w x src_h` to `dst_w x dst_h`.
fn pad_plane(dst: &mut [u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) {
    if dst_w > src_w {
        for r in 0..src_h {
            let drow = &mut dst[r * dst_w..r * dst_w + dst_w];
            let edge = drow[src_w - 1];
            drow[src_w..].fill(edge);
        }
    }
    if dst_h > src_h {
        let last_start = (src_h - 1) * dst_w;
        for r in src_h..dst_h {
            dst.copy_within(last_start..last_start + dst_w, r * dst_w);
        }
    }
}

fn copy_and_pad_plane(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    for r in 0..src_h {
        let srow = &src[r * src_w..r * src_w + src_w];
        dst[r * dst_w..r * dst_w + src_w].copy_from_slice(srow);
    }
    pad_plane(dst, src_w, src_h, dst_w, dst_h);
}

/// Edge-replicate a frame's visible `width x height` borders out to `coded_w x coded_h`
/// so `(0, 0)` inter prediction reads exact AV1 §7.11.3.4 clamped `LAST_FRAME` samples.
fn pad_frame_edges(frame: &mut Frame) {
    if frame.coded_w == frame.width && frame.coded_h == frame.height {
        return;
    }
    pad_plane(
        &mut frame.y,
        frame.width,
        frame.height,
        frame.coded_w,
        frame.coded_h,
    );
    pad_plane(
        &mut frame.u,
        frame.width / 2,
        frame.height / 2,
        frame.coded_w / 2,
        frame.coded_h / 2,
    );
    pad_plane(
        &mut frame.v,
        frame.width / 2,
        frame.height / 2,
        frame.coded_w / 2,
        frame.coded_h / 2,
    );
}

/// Convert the even-aligned sub-rectangle `[x0..x1) x [y0..y1)` of an
/// `xrgb8888` (`[B, G, R, X]`) buffer to full-range BT.709 YUV 4:2:0 in `dst`,
/// replicating right/bottom padding edges only when the rectangle touches the
/// frame boundary.
#[allow(
    clippy::too_many_arguments,
    reason = "sub-rectangle XRGB conversion parameters"
)]
fn xrgb8888_to_i420_rect(
    xrgb: &[u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    dst: &mut Frame,
) {
    debug_assert!(
        x0.is_multiple_of(2)
            && y0.is_multiple_of(2)
            && x1.is_multiple_of(2)
            && y1.is_multiple_of(2)
    );
    debug_assert!(x0 < x1 && x1 <= w && y0 < y1 && y1 <= h);

    let y_stride = dst.coded_w;
    let uv_stride = dst.coded_w / 2;

    // Full-range BT.709 (16-bit fixed-point weights):
    // Y =  0.2126 R + 0.7152 G + 0.0722 B
    // U = -0.1146 R - 0.3854 G + 0.5000 B + 128
    // V =  0.5000 R - 0.4542 G - 0.0458 B + 128
    for r in (y0..y1).step_by(2) {
        let row0 = r * w * 4;
        let row1 = (r + 1) * w * 4;
        for c in (x0..x1).step_by(2) {
            let mut sum_r = 0i32;
            let mut sum_g = 0i32;
            let mut sum_b = 0i32;
            for &(dy, base) in &[(0usize, row0), (1usize, row1)] {
                for dx in 0..2 {
                    let off = base + (c + dx) * 4;
                    let b = i32::from(xrgb[off]);
                    let g = i32::from(xrgb[off + 1]);
                    let red = i32::from(xrgb[off + 2]);
                    let y = ((13933 * red + 46871 * g + 4732 * b + 32768) >> 16).clamp(0, 255);
                    dst.y[(r + dy) * y_stride + (c + dx)] = y as u8;
                    sum_r += red;
                    sum_g += g;
                    sum_b += b;
                }
            }
            // Average 2x2 RGB block for 4:2:0 chroma.
            let ar = (sum_r + 2) >> 2;
            let ag = (sum_g + 2) >> 2;
            let ab = (sum_b + 2) >> 2;
            let u = (((-7509 * ar - 25259 * ag + 32768 * ab + 32768) >> 16) + 128).clamp(0, 255);
            let v = (((32768 * ar - 29763 * ag - 3005 * ab + 32768) >> 16) + 128).clamp(0, 255);
            dst.u[(r / 2) * uv_stride + (c / 2)] = u as u8;
            dst.v[(r / 2) * uv_stride + (c / 2)] = v as u8;
        }
    }

    // Pad right edge inside `[y0..y1)` if this rectangle touches the right frame border.
    let cx1 = if x1 == w { dst.coded_w } else { x1 };
    if cx1 > x1 {
        for r in y0..y1 {
            let edge = dst.y[r * y_stride + (x1 - 1)];
            dst.y[r * y_stride + x1..r * y_stride + cx1].fill(edge);
        }
        let ux1 = x1 / 2;
        let ucx1 = cx1 / 2;
        for r in (y0 / 2)..(y1 / 2) {
            let ue = dst.u[r * uv_stride + (ux1 - 1)];
            dst.u[r * uv_stride + ux1..r * uv_stride + ucx1].fill(ue);
            let ve = dst.v[r * uv_stride + (ux1 - 1)];
            dst.v[r * uv_stride + ux1..r * uv_stride + ucx1].fill(ve);
        }
    }

    // Pad bottom edge across `[x0..cx1)` if this rectangle touches the bottom frame border.
    let cy1 = if y1 == h { dst.coded_h } else { y1 };
    if cy1 > y1 {
        let last_y = (y1 - 1) * y_stride;
        for r in y1..cy1 {
            dst.y
                .copy_within(last_y + x0..last_y + cx1, r * y_stride + x0);
        }
        let ux0 = x0 / 2;
        let ucx1 = cx1 / 2;
        let last_uv = (y1 / 2 - 1) * uv_stride;
        for r in (y1 / 2)..(cy1 / 2) {
            dst.u
                .copy_within(last_uv + ux0..last_uv + ucx1, r * uv_stride + ux0);
            dst.v
                .copy_within(last_uv + ux0..last_uv + ucx1, r * uv_stride + ux0);
        }
    }
}

/// Partition symbols (AV1 §5.11.4).
const PARTITION_NONE: usize = 0;
const PARTITION_SPLIT: usize = 3;

/// Partitions counted as "split" in `split_or_horz` (`!has_rows && has_cols`, AV1 §8.3.2).
/// `HorzB` has a full-width top half, so it groups with `Horz`, not `Split`.
const VERT_ALIKE: [usize; 6] = [2, 3, 4, 6, 7, 9];
/// Partitions counted as "split" in `split_or_vert` (`has_rows && !has_cols`, AV1 §8.3.2).
/// `VertB` has a full-height left half, so it groups with `Vert`, not `Split`.
const HORZ_ALIKE: [usize; 6] = [1, 3, 4, 5, 6, 8];

/// Compute the fixed binary inverse CDF (`icdf0 = P(split)`) for border
/// `split_or_horz` / `split_or_vert` from a 10-symbol partition inverse CDF.
fn gather_split_icdf(icdf: &[u16; 10], alike: &[usize]) -> u16 {
    let mut sum = 0u32;
    for &p in alike {
        debug_assert!(p > 0);
        let hi = u32::from(icdf[p - 1]);
        let lo = u32::from(icdf[p]);
        sum += hi - lo;
    }
    sum as u16
}

/// Map square block size in 4x4 MI units (`2` = 8x8, `4` = 16x16, `8` = 32x32,
/// `16` = 64x64) to AV1 `Size_Group[MiSize]` for inter-frame intra `y_mode`.
#[inline]
const fn size_group(size_mi: usize) -> usize {
    match size_mi {
        2 => 1,
        4 => 2,
        _ => 3,
    }
}

/// Pure-Rust AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks, 1 tile) encoder.
#[derive(Debug)]
pub struct Encoder {
    config: Config,
    reconstructed: Frame,
    reference: Option<Frame>,
    staging: Frame,
    saved_cdfs: Box<FrameCdfs>,
    has_reference: bool,
    #[cfg(test)]
    last_xrgb_converted_sbs: usize,
    #[cfg(test)]
    last_tx_blocks_coded: usize,
    #[cfg(test)]
    last_palette_blocks_coded: usize,
    #[cfg(test)]
    last_mv_blocks_coded: usize,
}

impl Encoder {
    /// Create a new AV1 encoder for `config`.
    pub fn new(config: Config) -> Result<Self, Error> {
        config.validate()?;
        let reconstructed = Frame::new(config.width, config.height)?;
        let staging = Frame::new(config.width, config.height)?;
        let saved_cdfs = FrameCdfs::new(config.base_q_idx);
        Ok(Self {
            config,
            reconstructed,
            reference: None,
            staging,
            saved_cdfs,
            has_reference: false,
            #[cfg(test)]
            last_xrgb_converted_sbs: 0,
            #[cfg(test)]
            last_tx_blocks_coded: 0,
            #[cfg(test)]
            last_palette_blocks_coded: 0,
            #[cfg(test)]
            last_mv_blocks_coded: 0,
        })
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// Number of 64x64 superblock columns for the configured frame width.
    pub fn superblock_cols(&self) -> usize {
        (self.config.width as usize).div_ceil(SUPERBLOCK_SIZE)
    }

    /// Number of 64x64 superblock rows for the configured frame height.
    pub fn superblock_rows(&self) -> usize {
        (self.config.height as usize).div_ceil(SUPERBLOCK_SIZE)
    }

    /// Minimum number of `u64` words required in the `dirty_mask` passed to
    /// [`Self::encode_inter`] and [`Self::encode_inter_xrgb`].
    pub fn dirty_mask_words(&self) -> usize {
        dirty_mask_words(self.config.width, self.config.height)
    }

    /// The encoder's internal reconstructed reference frame (`LAST_FRAME`) from
    /// the most recently encoded frame.
    pub fn reconstructed(&self) -> &Frame {
        &self.reconstructed
    }

    /// Encode an AV1 Sequence Header OBU for this encoder's configuration.
    pub fn sequence_header_obu(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        write_sequence_header(&mut out, self.config.width, self.config.height);
        out
    }

    /// Encode an I420 frame as an AV1 temporal unit (Temporal Delimiter OBU +
    /// Sequence Header OBU + single-tile Keyframe `OBU_FRAME`), updating
    /// `self.reconstructed()` bit-identically to a conformant AV1 decoder.
    pub fn encode_keyframe(&mut self, src: &Frame) -> Result<Vec<u8>, Error> {
        self.validate_frame_dims(src)?;

        #[cfg(test)]
        {
            self.last_xrgb_converted_sbs = 0;
        }
        let tile_bytes = self.encode_tile_impl(Some(src), None, self.config.base_q_idx, &[]);
        pad_frame_edges(&mut self.reconstructed);
        self.has_reference = true;

        Ok(self.wrap_temporal_unit(FrameKind::Key, self.config.base_q_idx, &tile_bytes))
    }

    /// Convert a Wayland / virtio-gpu `xrgb8888` (`[B, G, R, X]`) buffer and
    /// encode it as an AV1 keyframe temporal unit.
    pub fn encode_keyframe_xrgb(&mut self, xrgb: &[u8]) -> Result<Vec<u8>, Error> {
        self.encode_keyframe_xrgb_at(xrgb, self.config.base_q_idx)
    }

    /// Encode an `xrgb8888` buffer as [`Self::encode_keyframe_xrgb`] does, at
    /// `q_idx`. At a settle frame's, the keyframe needs no settle frame after
    /// it. The inter frames that follow stay at the configured `base_q_idx`.
    pub fn encode_keyframe_xrgb_at(&mut self, xrgb: &[u8], q_idx: u8) -> Result<Vec<u8>, Error> {
        self.validate_xrgb_len(xrgb)?;
        let w = self.config.width as usize;
        let h = self.config.height as usize;
        xrgb8888_to_i420_rect(xrgb, w, h, 0, 0, w, h, &mut self.staging);

        #[cfg(test)]
        {
            self.last_xrgb_converted_sbs = self.superblock_cols() * self.superblock_rows();
        }
        let tile_bytes = self.encode_tile_impl(None, None, q_idx, &[]);
        pad_frame_edges(&mut self.reconstructed);
        self.has_reference = true;

        Ok(self.wrap_temporal_unit(FrameKind::Key, q_idx, &tile_bytes))
    }

    /// Encode an I420 frame as a damage-driven AV1 inter temporal unit
    /// (Temporal Delimiter OBU + single-tile Inter `OBU_FRAME` referencing
    /// `LAST_FRAME`).
    ///
    /// `dirty_mask` holds one bit per 64x64 superblock in raster order
    /// (`bit = sb_row * sb_cols + sb_col`, word `bit / 64`, bit offset `bit % 64`)
    /// and must contain at least [`Self::dirty_mask_words`] words (`[u64; 5]` for
    /// 1280x800). Clean superblocks emit O(1) `(0, 0)` inter `SKIP` blocks with
    /// zero transform work and never read `src`.
    pub fn encode_inter(&mut self, src: &Frame, dirty_mask: &[u64]) -> Result<Vec<u8>, Error> {
        self.encode_inter_with_hints(src, dirty_mask, &[])
    }

    /// Encode an I420 frame as a damage-driven AV1 inter temporal unit,
    /// validating untrusted motion `hints` against `LAST_FRAME` to reuse exact
    /// integer motion vectors on moved windows and scrolled regions.
    pub fn encode_inter_with_hints(
        &mut self,
        src: &Frame,
        dirty_mask: &[u64],
        hints: &[MotionHint],
    ) -> Result<Vec<u8>, Error> {
        if !self.has_reference {
            return Err(Error::MissingReferenceFrame);
        }
        self.validate_frame_dims(src)?;
        self.validate_dirty_mask(dirty_mask)?;

        #[cfg(test)]
        {
            self.last_xrgb_converted_sbs = 0;
        }
        let tile_bytes =
            self.encode_tile_impl(Some(src), Some(dirty_mask), self.config.base_q_idx, hints);
        pad_frame_edges(&mut self.reconstructed);

        Ok(self.wrap_temporal_unit(FrameKind::Inter, self.config.base_q_idx, &tile_bytes))
    }

    /// Encode a Wayland / virtio-gpu `xrgb8888` (`[B, G, R, X]`) buffer as a
    /// damage-driven AV1 inter temporal unit.
    ///
    /// Only superblocks whose bit is set in `dirty_mask` are converted from
    /// XRGB8888 to I420; clean superblocks perform zero XRGB-to-I420 conversion
    /// and zero transform work.
    pub fn encode_inter_xrgb(&mut self, xrgb: &[u8], dirty_mask: &[u64]) -> Result<Vec<u8>, Error> {
        self.encode_inter_xrgb_with_hints(xrgb, dirty_mask, &[])
    }

    /// Encode an `xrgb8888` buffer as a damage-driven AV1 inter temporal unit,
    /// validating untrusted motion `hints` against `LAST_FRAME`.
    pub fn encode_inter_xrgb_with_hints(
        &mut self,
        xrgb: &[u8],
        dirty_mask: &[u64],
        hints: &[MotionHint],
    ) -> Result<Vec<u8>, Error> {
        if !self.has_reference {
            return Err(Error::MissingReferenceFrame);
        }
        self.validate_xrgb_len(xrgb)?;
        self.validate_dirty_mask(dirty_mask)?;

        self.stage_dirty_xrgb(xrgb, dirty_mask);

        let tile_bytes =
            self.encode_tile_impl(None, Some(dirty_mask), self.config.base_q_idx, hints);
        pad_frame_edges(&mut self.reconstructed);

        Ok(self.wrap_temporal_unit(FrameKind::Inter, self.config.base_q_idx, &tile_bytes))
    }

    /// Encode a higher-quality settle inter frame at `settle_q_idx` over the
    /// dirty superblocks in `dirty_mask` that still differ from `LAST_FRAME`
    /// beyond the crisp settle tolerance. Returns `Ok(None)` when every dirty
    /// superblock is already crisp (avoiding redundant settle frames).
    pub fn encode_settle(
        &mut self,
        src: &Frame,
        dirty_mask: &[u64],
        settle_q_idx: u8,
    ) -> Result<Option<Vec<u8>>, Error> {
        if !self.has_reference {
            return Err(Error::MissingReferenceFrame);
        }
        self.validate_frame_dims(src)?;
        self.validate_dirty_mask(dirty_mask)?;

        #[cfg(test)]
        {
            self.last_xrgb_converted_sbs = 0;
        }
        let Some(refine_mask) = self.build_settle_mask(src, dirty_mask, settle_q_idx) else {
            return Ok(None);
        };
        let tile_bytes = self.encode_tile_impl(Some(src), Some(&refine_mask), settle_q_idx, &[]);
        pad_frame_edges(&mut self.reconstructed);

        Ok(Some(self.wrap_temporal_unit(
            FrameKind::Inter,
            settle_q_idx,
            &tile_bytes,
        )))
    }

    /// Encode a higher-quality settle inter frame from an `xrgb8888` buffer at
    /// `settle_q_idx`. Returns `Ok(None)` when every superblock in `dirty_mask`
    /// is already within crisp settle tolerance of `LAST_FRAME`.
    pub fn encode_settle_xrgb(
        &mut self,
        xrgb: &[u8],
        dirty_mask: &[u64],
        settle_q_idx: u8,
    ) -> Result<Option<Vec<u8>>, Error> {
        if !self.has_reference {
            return Err(Error::MissingReferenceFrame);
        }
        self.validate_xrgb_len(xrgb)?;
        self.validate_dirty_mask(dirty_mask)?;

        self.stage_dirty_xrgb(xrgb, dirty_mask);
        let Some(refine_mask) = self.build_settle_mask(&self.staging, dirty_mask, settle_q_idx)
        else {
            return Ok(None);
        };
        let tile_bytes = self.encode_tile_impl(None, Some(&refine_mask), settle_q_idx, &[]);
        pad_frame_edges(&mut self.reconstructed);

        Ok(Some(self.wrap_temporal_unit(
            FrameKind::Inter,
            settle_q_idx,
            &tile_bytes,
        )))
    }

    /// Encode an inter temporal unit that shows the decoder's last frame
    /// again, in a few bytes. It takes nothing from the encoder but its size
    /// and leaves the decoder as it was, so it can follow any frame, even
    /// when the encoder has gone on past it, and any frame can follow it.
    pub fn repeat_frame(&self) -> Vec<u8> {
        let q_idx = self.config.base_q_idx;
        let (tile_bytes, ..) = encode_tile_inner(
            q_idx,
            true,
            Some(&vec![0; self.dirty_mask_words()]),
            &[],
            FrameCdfs::new(q_idx),
            None,
            // A clean superblock neither reads nor writes a pixel.
            &mut self.reconstructed.clone(),
            &self.staging,
        );
        self.wrap_temporal_unit(FrameKind::Repeat, q_idx, &tile_bytes)
    }

    fn stage_dirty_xrgb(&mut self, xrgb: &[u8], dirty_mask: &[u64]) {
        let w = self.config.width as usize;
        let h = self.config.height as usize;
        let sb_cols = self.superblock_cols();
        let sb_rows = self.superblock_rows();
        let mut converted = 0usize;
        for sb_row in 0..sb_rows {
            let y0 = sb_row * SUPERBLOCK_SIZE;
            let y1 = (y0 + SUPERBLOCK_SIZE).min(h);
            for sb_col in 0..sb_cols {
                if !is_sb_dirty(dirty_mask, sb_cols, sb_col, sb_row) {
                    continue;
                }
                let x0 = sb_col * SUPERBLOCK_SIZE;
                let x1 = (x0 + SUPERBLOCK_SIZE).min(w);
                xrgb8888_to_i420_rect(xrgb, w, h, x0, y0, x1, y1, &mut self.staging);
                converted += 1;
            }
        }
        #[cfg(test)]
        {
            self.last_xrgb_converted_sbs = converted;
        }
        let _ = converted;
    }

    /// Filter `dirty_mask` down to superblocks whose visible Y/U/V samples
    /// differ from `self.reconstructed` by more than the crisp settle threshold.
    fn build_settle_mask(
        &self,
        src: &Frame,
        dirty_mask: &[u64],
        settle_q_idx: u8,
    ) -> Option<Vec<u64>> {
        let tol = if settle_q_idx == 0 {
            0
        } else {
            (settle_q_idx / 2).clamp(2, 6)
        };
        let sb_cols = self.superblock_cols();
        let sb_rows = self.superblock_rows();
        let mut refine = vec![0u64; self.dirty_mask_words()];
        let mut any = false;
        for sb_row in 0..sb_rows {
            let y0 = sb_row * SUPERBLOCK_SIZE;
            let y1 = (y0 + SUPERBLOCK_SIZE).min(src.height);
            for sb_col in 0..sb_cols {
                if !is_sb_dirty(dirty_mask, sb_cols, sb_col, sb_row) {
                    continue;
                }
                let x0 = sb_col * SUPERBLOCK_SIZE;
                let x1 = (x0 + SUPERBLOCK_SIZE).min(src.width);
                if sb_exceeds_tol(src, &self.reconstructed, x0, y0, x1, y1, tol) {
                    let idx = sb_row * sb_cols + sb_col;
                    refine[idx / 64] |= 1u64 << (idx % 64);
                    any = true;
                }
            }
        }
        any.then_some(refine)
    }

    fn wrap_temporal_unit(&self, kind: FrameKind, base_q_idx: u8, tile_bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + tile_bytes.len());
        write_temporal_delimiter(&mut out);
        if kind == FrameKind::Key {
            write_sequence_header(&mut out, self.config.width, self.config.height);
        }
        write_frame_obu(
            &mut out,
            FrameHeaderParams {
                kind,
                width: self.config.width,
                height: self.config.height,
                base_q_idx,
                disable_cdf_update: false,
                allow_screen_content_tools: true,
            },
            tile_bytes,
        );
        out
    }

    fn validate_frame_dims(&self, src: &Frame) -> Result<(), Error> {
        if src.width != self.config.width as usize || src.height != self.config.height as usize {
            return Err(Error::FrameDimensionsMismatch {
                expected_width: self.config.width,
                expected_height: self.config.height,
                actual_width: src.width as u32,
                actual_height: src.height as u32,
            });
        }
        Ok(())
    }

    fn validate_xrgb_len(&self, xrgb: &[u8]) -> Result<(), Error> {
        let expected = self.config.width as usize * self.config.height as usize * 4;
        if xrgb.len() != expected {
            return Err(Error::InvalidBufferSize {
                expected,
                actual: xrgb.len(),
            });
        }
        Ok(())
    }

    fn validate_dirty_mask(&self, dirty_mask: &[u64]) -> Result<(), Error> {
        let expected_words = self.dirty_mask_words();
        if dirty_mask.len() < expected_words {
            return Err(Error::InvalidDirtyMaskSize {
                expected_words,
                actual_words: dirty_mask.len(),
            });
        }
        Ok(())
    }

    fn encode_tile_impl(
        &mut self,
        src: Option<&Frame>,
        dirty_mask: Option<&[u64]>,
        frame_q_idx: u8,
        hints: &[MotionHint],
    ) -> Vec<u8> {
        let is_inter_frame = dirty_mask.is_some();
        let cdfs = if is_inter_frame {
            self.saved_cdfs.clone()
        } else {
            FrameCdfs::new(frame_q_idx)
        };
        let valid_hints = if is_inter_frame && !hints.is_empty() {
            sanitize_hints(
                hints,
                self.config.width as usize,
                self.config.height as usize,
            )
        } else {
            Vec::new()
        };
        let ref_frame = if !valid_hints.is_empty() {
            let rf = self.reference.get_or_insert_with(|| {
                Frame::new(self.config.width, self.config.height)
                    .expect("validated encoder dimensions")
            });
            rf.copy_from(&self.reconstructed);
            Some(&*rf)
        } else {
            None
        };
        let src_ref = src.unwrap_or(&self.staging);
        let (tile_bytes, mut end_cdfs, tx_coded, pal_coded, mv_coded) = encode_tile_inner(
            frame_q_idx,
            is_inter_frame,
            dirty_mask,
            &valid_hints,
            cdfs,
            ref_frame,
            &mut self.reconstructed,
            src_ref,
        );
        end_cdfs.reset_counters();
        self.saved_cdfs = end_cdfs;
        #[cfg(test)]
        {
            self.last_tx_blocks_coded = tx_coded;
            self.last_palette_blocks_coded = pal_coded;
            self.last_mv_blocks_coded = mv_coded;
        }
        let _ = (tx_coded, pal_coded, mv_coded);
        tile_bytes
    }
}

/// Whether any visible Y, U, or V sample inside `[x0..x1) x [y0..y1)` differs
/// between `src` and `recon` by more than `tol`.
fn sb_exceeds_tol(
    src: &Frame,
    recon: &Frame,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    tol: u8,
) -> bool {
    let stride = src.coded_w;
    for r in y0..y1 {
        let sr = &src.y[r * stride + x0..r * stride + x1];
        let rr = &recon.y[r * stride + x0..r * stride + x1];
        if sr.iter().zip(rr).any(|(&a, &b)| a.abs_diff(b) > tol) {
            return true;
        }
    }
    let uv_stride = stride / 2;
    let ux0 = x0 / 2;
    let ux1 = x1 / 2;
    for r in (y0 / 2)..(y1 / 2) {
        let su = &src.u[r * uv_stride + ux0..r * uv_stride + ux1];
        let ru = &recon.u[r * uv_stride + ux0..r * uv_stride + ux1];
        if su.iter().zip(ru).any(|(&a, &b)| a.abs_diff(b) > tol) {
            return true;
        }
        let sv = &src.v[r * uv_stride + ux0..r * uv_stride + ux1];
        let rv = &recon.v[r * uv_stride + ux0..r * uv_stride + ux1];
        if sv.iter().zip(rv).any(|(&a, &b)| a.abs_diff(b) > tol) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments, reason = "internal tile encoder entry")]
fn encode_tile_inner(
    base_q_idx: u8,
    is_inter_frame: bool,
    dirty_mask: Option<&[u64]>,
    hints: &[ValidHint],
    cdfs: Box<FrameCdfs>,
    ref_frame: Option<&Frame>,
    recon: &mut Frame,
    src: &Frame,
) -> (Vec<u8>, Box<FrameCdfs>, usize, usize, usize) {
    let mi_cols = recon.coded_w / 4;
    let mi_rows = recon.coded_h / 4;
    let sb_cols = recon.width.div_ceil(SUPERBLOCK_SIZE);
    let mut state = TileState::new(
        base_q_idx,
        is_inter_frame,
        hints,
        mi_cols,
        mi_rows,
        cdfs,
        ref_frame,
        recon,
        src,
    );

    for sb_row in (0..mi_rows).step_by(16) {
        state.start_sb_row();
        let sb_r = sb_row / 16;
        for sb_col in (0..mi_cols).step_by(16) {
            state.start_superblock(sb_col, sb_row);
            let sb_dirty = dirty_mask.is_none_or(|m| is_sb_dirty(m, sb_cols, sb_col / 16, sb_r));
            state.encode_partition(sb_col, sb_row, 16, sb_dirty);
        }
    }

    let tx_coded = state.tx_blocks_coded;
    let pal_coded = state.palette_blocks_coded;
    let mv_coded = state.mv_blocks_coded;
    let end_cdfs = state.cdfs;
    let tile_bytes = state.enc.finalize();
    (tile_bytes, end_cdfs, tx_coded, pal_coded, mv_coded)
}

/// Reusable scratch buffers for tile encoding (keeps stack frames tiny and
/// avoids per-block heap allocations).
struct Scratch {
    pred: [u8; 64 * 64],
    best_y_pred: [u8; 64 * 64],
    u_pred: [u8; 32 * 32],
    v_pred: [u8; 32 * 32],
    res: [i16; 256],
    coeffs: [i32; 256],
    y_q: [i32; 256],
    y_dq: [i32; 256],
    u_q: [i32; 256],
    u_dq: [i32; 256],
    v_q: [i32; 256],
    v_dq: [i32; 256],
}

impl Scratch {
    fn new_boxed() -> Box<Self> {
        Box::new(Self {
            pred: [0; 64 * 64],
            best_y_pred: [0; 64 * 64],
            u_pred: [0; 32 * 32],
            v_pred: [0; 32 * 32],
            res: [0; 256],
            coeffs: [0; 256],
            y_q: [0; 256],
            y_dq: [0; 256],
            u_q: [0; 256],
            u_dq: [0; 256],
            v_q: [0; 256],
            v_dq: [0; 256],
        })
    }
}

/// Per-tile encoding state and neighbor context buffers.
struct TileState<'a> {
    enc: RangeEncoder,
    cdfs: Box<FrameCdfs>,
    scratch: Box<Scratch>,
    base_q_idx: u8,
    lossless: bool,
    is_inter_frame: bool,
    dc_q: i32,
    ac_q: i32,
    mi_cols: usize,
    mi_rows: usize,
    hints: &'a [ValidHint],
    ref_frame: Option<&'a Frame>,
    recon: &'a mut Frame,
    src: &'a Frame,
    tx_blocks_coded: usize,
    palette_blocks_coded: usize,
    mv_blocks_coded: usize,

    // Per-4x4-MI neighbor state for the tile.
    above_part_w_log2: Vec<u8>,
    left_part_h_log2: [u8; 16],
    above_skip: Vec<bool>,
    left_skip: [bool; 16],
    above_is_inter: Vec<bool>,
    left_is_inter: [bool; 16],
    above_y_mode: Vec<u8>,
    left_y_mode: [u8; 16],

    // Palette neighbor state.
    palette: PaletteState,

    // Motion grid and superblock decoded bitmask (for inter-frame `NewMvContext`).
    motion_grid: MotionGrid,
    decoded: DecodedUnits,

    // Per-4x4-unit coefficient entropy context (Y: 1 per MI; U/V: 1 per 2 MIs).
    above_coeff_y: Vec<u8>,
    left_coeff_y: [u8; 16],
    above_coeff_u: Vec<u8>,
    left_coeff_u: [u8; 8],
    above_coeff_v: Vec<u8>,
    left_coeff_v: [u8; 8],
}

impl<'a> TileState<'a> {
    #[allow(
        clippy::too_many_arguments,
        reason = "internal tile encoder constructor"
    )]
    fn new(
        base_q_idx: u8,
        is_inter_frame: bool,
        hints: &'a [ValidHint],
        mi_cols: usize,
        mi_rows: usize,
        cdfs: Box<FrameCdfs>,
        ref_frame: Option<&'a Frame>,
        recon: &'a mut Frame,
        src: &'a Frame,
    ) -> Self {
        let q = usize::from(base_q_idx);
        Self {
            enc: RangeEncoder::new(true),
            cdfs,
            scratch: Scratch::new_boxed(),
            base_q_idx,
            lossless: base_q_idx == 0,
            is_inter_frame,
            dc_q: DC_QLOOKUP[q],
            ac_q: AC_QLOOKUP[q],
            mi_cols,
            mi_rows,
            hints,
            ref_frame,
            recon,
            src,
            tx_blocks_coded: 0,
            palette_blocks_coded: 0,
            mv_blocks_coded: 0,
            above_part_w_log2: vec![0; mi_cols],
            left_part_h_log2: [0; 16],
            above_skip: vec![false; mi_cols],
            left_skip: [false; 16],
            above_is_inter: vec![false; mi_cols],
            left_is_inter: [false; 16],
            above_y_mode: vec![0; mi_cols],
            left_y_mode: [0; 16],
            palette: PaletteState::new(mi_cols),
            motion_grid: MotionGrid::new(mi_cols, mi_rows),
            decoded: DecodedUnits::new(mi_cols, mi_rows),
            above_coeff_y: vec![0; mi_cols],
            left_coeff_y: [0; 16],
            above_coeff_u: vec![0; mi_cols / 2],
            left_coeff_u: [0; 8],
            above_coeff_v: vec![0; mi_cols / 2],
            left_coeff_v: [0; 8],
        }
    }

    #[inline]
    fn ref_frame(&self) -> &Frame {
        self.ref_frame.unwrap_or(self.recon)
    }

    fn start_sb_row(&mut self) {
        self.left_part_h_log2.fill(0);
        self.left_skip.fill(false);
        self.left_is_inter.fill(false);
        self.left_y_mode.fill(0);
        self.palette.start_sb_row();
        self.left_coeff_y.fill(0);
        self.left_coeff_u.fill(0);
        self.left_coeff_v.fill(0);
    }

    fn start_superblock(&mut self, sb_col: usize, sb_row: usize) {
        self.decoded.start_superblock(sb_col, sb_row);
    }

    /// Recursively partition a square block of `size_mi` x `size_mi` 4x4 MI units
    /// (`16` = 64x64, `8` = 32x32, `4` = 16x16, `2` = 8x8).
    fn encode_partition(&mut self, mi_col: usize, mi_row: usize, size_mi: usize, dirty: bool) {
        if mi_row >= self.mi_rows || mi_col >= self.mi_cols {
            return;
        }
        let half = size_mi / 2;
        let has_rows = mi_row + half < self.mi_rows;
        let has_cols = mi_col + half < self.mi_cols;

        // If neither bottom nor right half is in-bounds, AV1 implies PARTITION_SPLIT
        // with no symbol coded.
        if !has_rows && !has_cols {
            self.encode_partition(mi_col, mi_row, half, dirty);
            return;
        }

        let bsl = size_mi.ilog2() as usize; // 1 for 8x8, 2 for 16x16, 3 for 32x32, 4 for 64x64
        let above = mi_row > 0 && usize::from(self.above_part_w_log2[mi_col]) < bsl;
        let left = mi_col > 0 && usize::from(self.left_part_h_log2[mi_row & 15]) < bsl;
        let p_ctx = (bsl - 1) * 4 + usize::from(left) * 2 + usize::from(above);

        // At frame borders where only one half is in bounds, always split down to
        // in-bounds square blocks (avoids rectangular transforms while staying 100% conformant).
        if !has_rows || !has_cols {
            let alike = if has_cols {
                &VERT_ALIKE[..]
            } else {
                &HORZ_ALIKE[..]
            };
            let icdf0 = gather_split_icdf(&self.cdfs.partition[p_ctx].icdf, alike);
            self.enc.encode_fixed_bool(true, icdf0);
            for &(dy, dx) in &[(0, 0), (0, half), (half, 0), (half, half)] {
                self.encode_partition(mi_col + dx, mi_row + dy, half, dirty);
            }
            return;
        }

        // Decide whether to split or code as a leaf block.
        let choice = self.choose_partition(mi_col, mi_row, size_mi, dirty);
        let sym = match choice {
            PartitionChoice::Split => PARTITION_SPLIT,
            PartitionChoice::IntraLeaf
            | PartitionChoice::IntraSkipLarge(_)
            | PartitionChoice::InterSkip
            | PartitionChoice::InterMvSkip(_)
            | PartitionChoice::DirtyInterLeaf => PARTITION_NONE,
        };
        let nsyms = if size_mi == 2 { 4 } else { 10 };
        self.enc
            .encode_symbol(sym, &mut self.cdfs.partition[p_ctx], nsyms);

        match choice {
            PartitionChoice::Split => {
                for &(dy, dx) in &[(0, 0), (0, half), (half, 0), (half, half)] {
                    self.encode_partition(mi_col + dx, mi_row + dy, half, dirty);
                }
            }
            PartitionChoice::IntraLeaf => self.encode_intra_leaf(mi_col, mi_row, size_mi, None),
            PartitionChoice::IntraSkipLarge(mode) => {
                self.encode_intra_leaf(mi_col, mi_row, size_mi, Some(mode));
            }
            PartitionChoice::InterSkip => {
                self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, Mv::ZERO, false);
            }
            PartitionChoice::InterMvSkip(mv) => {
                self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, mv, true);
            }
            PartitionChoice::DirtyInterLeaf => {
                self.encode_dirty_inter_leaf(mi_col, mi_row, size_mi);
            }
        }
    }

    /// Decide whether to split a square block `size_mi` (`16`, `8`, `4`, `2`).
    fn choose_partition(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        dirty: bool,
    ) -> PartitionChoice {
        // Any block that extends past the coded frame boundary must split down
        // to in-bounds square blocks (possible when `has_rows && has_cols` holds
        // on partial superblocks with coded dimension mod 64 in {24, 40, 48, 56}).
        if mi_col + size_mi > self.mi_cols || mi_row + size_mi > self.mi_rows {
            return PartitionChoice::Split;
        }

        // Clean regions in an inter frame emit O(1) `(0, 0)` inter SKIP immediately
        // with zero pixel reads and zero transform work.
        if self.is_inter_frame && !dirty {
            return PartitionChoice::InterSkip;
        }

        // Inside a dirty inter superblock, unchanged sub-blocks also skip immediately.
        if self.is_inter_frame
            && size_mi >= 4
            && self.inter_block_unchanged(mi_col, mi_row, size_mi)
        {
            return PartitionChoice::InterSkip;
        }

        // Validate any overlapping compositor motion hints for exact/near-exact inter SKIP
        // on 64x64, 32x32, and 16x16 blocks (leaving predictions in `self.scratch`).
        if self.is_inter_frame
            && size_mi >= 4
            && !self.hints.is_empty()
            && let Some(mv) = self.try_hint_mv_skip(mi_col, mi_row, size_mi)
        {
            return PartitionChoice::InterMvSkip(mv);
        }

        if size_mi <= 2 {
            return if self.is_inter_frame {
                PartitionChoice::DirtyInterLeaf
            } else {
                PartitionChoice::IntraLeaf
            };
        }

        if self.lossless {
            // Lossless uses 4x4 WHT; coding at 8x8 keeps blocks compact and crisp.
            return PartitionChoice::Split;
        }

        if size_mi >= 8 {
            // 64x64 and 32x32 can be coded directly only when flat enough to skip
            // with zero residual (no 32x32 or 64x64 transform needed).
            return match self.try_skip_large(mi_col, mi_row, size_mi) {
                Some(mode) => PartitionChoice::IntraSkipLarge(mode),
                None => PartitionChoice::Split,
            };
        }

        // For 16x16 (`size_mi == 4`): split to 8x8 if high detail (sharp desktop text/edges)
        // or if only part of a dirty inter 16x16 block matches LAST_FRAME or a hint MV.
        if self.has_high_detail_16x16(mi_col, mi_row)
            || (self.is_inter_frame
                && (self.has_partial_change_16x16(mi_col, mi_row)
                    || (!self.hints.is_empty()
                        && self.has_partial_hint_match_16x16(mi_col, mi_row))))
        {
            PartitionChoice::Split
        } else if self.is_inter_frame {
            PartitionChoice::DirtyInterLeaf
        } else {
            PartitionChoice::IntraLeaf
        }
    }

    #[inline]
    fn inter_skip_tolerance(&self) -> u8 {
        if self.lossless {
            0
        } else {
            (self.base_q_idx / 48).min(1)
        }
    }

    /// Check whether a square block in a dirty superblock matches `LAST_FRAME`
    /// closely enough across Y, U, and V to emit as `(0, 0)` inter `SKIP`.
    fn inter_block_unchanged(&self, mi_col: usize, mi_row: usize, size_mi: usize) -> bool {
        let tol = self.inter_skip_tolerance();
        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let rf = self.ref_frame();
        if !planes_match_within(&self.src.y, &rf.y, self.src.coded_w, x, y, size, tol) {
            return false;
        }
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.src.coded_w / 2;
        planes_match_within(&self.src.u, &rf.u, uv_stride, uv_x, uv_y, uv_size, tol)
            && planes_match_within(&self.src.v, &rf.v, uv_stride, uv_x, uv_y, uv_size, tol)
    }

    /// Check if at least one 8x8 quadrant of a dirty 16x16 block is unchanged
    /// from `LAST_FRAME` (so splitting to 8x8 lets unchanged quadrants inter-skip).
    fn has_partial_change_16x16(&self, mi_col: usize, mi_row: usize) -> bool {
        let tol = self.inter_skip_tolerance();
        let x = mi_col * 4;
        let y = mi_row * 4;
        let rf = self.ref_frame();
        for &(dy, dx) in &[(0usize, 0usize), (0, 8), (8, 0), (8, 8)] {
            if planes_match_within(&self.src.y, &rf.y, self.src.coded_w, x + dx, y + dy, 8, tol) {
                return true;
            }
        }
        false
    }

    /// Check if `mv` keeps the entire `size x size` reference rectangle inside
    /// visible frame bounds and can be coded against `stack` within `±MAX_MV_PIXELS`.
    fn hint_mv_usable(&self, x: usize, y: usize, size: usize, mv: Mv, stack: &MvStack) -> bool {
        let rx = x as i32 + mv.col_px();
        let ry = y as i32 + mv.row_px();
        if rx < 0
            || ry < 0
            || rx + size as i32 > self.src.width as i32
            || ry + size as i32 > self.src.height as i32
        {
            return false;
        }
        if stack.count > 0 && (0..stack.count.min(4)).any(|i| stack.vector(i) == mv) {
            return true;
        }
        let max_drl = stack.count.clamp(1, 3);
        (0..max_drl).any(|i| {
            let pred = stack.vector(i);
            (mv.row_px() - pred.row_px()).abs() <= MAX_MV_PIXELS
                && (mv.col_px() - pred.col_px()).abs() <= MAX_MV_PIXELS
        })
    }

    /// Predict Y, U, and V for `(x, y, size)` from `LAST_FRAME` using `mv` into
    /// `self.scratch.{best_y_pred, u_pred, v_pred}`.
    fn predict_inter_block_into_scratch(&mut self, x: usize, y: usize, size: usize, mv: Mv) {
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;
        let rf = self.ref_frame.unwrap_or(self.recon);
        predict_inter_plane(
            &rf.y,
            rf.coded_w,
            rf.width,
            rf.height,
            x,
            y,
            size,
            mv.row_px(),
            mv.col_px(),
            false,
            &mut self.scratch.best_y_pred[..area_y],
        );
        predict_inter_plane(
            &rf.u,
            rf.coded_w / 2,
            rf.width / 2,
            rf.height / 2,
            uv_x,
            uv_y,
            uv_size,
            mv.row_px(),
            mv.col_px(),
            true,
            &mut self.scratch.u_pred[..area_uv],
        );
        predict_inter_plane(
            &rf.v,
            rf.coded_w / 2,
            rf.width / 2,
            rf.height / 2,
            uv_x,
            uv_y,
            uv_size,
            mv.row_px(),
            mv.col_px(),
            true,
            &mut self.scratch.v_pred[..area_uv],
        );
    }

    /// Test overlapping motion hints for an exact/near-exact inter SKIP match
    /// on a `size_mi x size_mi` block. On success, leaves the winning Y/U/V
    /// predictions in `self.scratch.{best_y_pred, u_pred, v_pred}`.
    fn try_hint_mv_skip(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) -> Option<Mv> {
        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.src.coded_w / 2;
        let area_uv = uv_size * uv_size;
        let tol = self.inter_skip_tolerance();

        let mut stack = None;
        for hint in self.hints {
            if !hint.overlaps(x, y, size) {
                continue;
            }
            let st = *stack.get_or_insert_with(|| {
                self.motion_grid
                    .find_mv_stack(mi_col, mi_row, size_mi, &self.decoded)
            });
            if !self.hint_mv_usable(x, y, size, hint.mv, &st) {
                continue;
            }
            // Fast luma check before touching chroma.
            let rf = self.ref_frame.unwrap_or(self.recon);
            let rx = (x as i32 + hint.mv.col_px()) as usize;
            let ry = (y as i32 + hint.mv.row_px()) as usize;
            if !planes_match_offset_within(
                &self.src.y,
                &rf.y,
                self.src.coded_w,
                x,
                y,
                rx,
                ry,
                size,
                tol,
            ) {
                continue;
            }
            self.predict_inter_block_into_scratch(x, y, size, hint.mv);
            if pred_matches_within(
                &self.src.u,
                uv_stride,
                uv_x,
                uv_y,
                uv_size,
                &self.scratch.u_pred[..area_uv],
                tol,
            ) && pred_matches_within(
                &self.src.v,
                uv_stride,
                uv_x,
                uv_y,
                uv_size,
                &self.scratch.v_pred[..area_uv],
                tol,
            ) {
                return Some(hint.mv);
            }
        }
        None
    }

    /// Check whether at least one 8x8 quadrant of a 16x16 block matches an
    /// overlapping hint MV in luma (so splitting to 8x8 lets that quadrant skip).
    fn has_partial_hint_match_16x16(&self, mi_col: usize, mi_row: usize) -> bool {
        let tol = self.inter_skip_tolerance();
        let x = mi_col * 4;
        let y = mi_row * 4;
        let rf = self.ref_frame();
        for hint in self.hints {
            if !hint.overlaps(x, y, 16) {
                continue;
            }
            for &(dy, dx) in &[(0usize, 0usize), (0, 8), (8, 0), (8, 8)] {
                let qx = x + dx;
                let qy = y + dy;
                let rx = qx as i32 + hint.mv.col_px();
                let ry = qy as i32 + hint.mv.row_px();
                if rx < 0
                    || ry < 0
                    || rx + 8 > self.src.width as i32
                    || ry + 8 > self.src.height as i32
                {
                    continue;
                }
                if planes_match_offset_within(
                    &self.src.y,
                    &rf.y,
                    self.src.coded_w,
                    qx,
                    qy,
                    rx as usize,
                    ry as usize,
                    8,
                    tol,
                ) {
                    return true;
                }
            }
        }
        false
    }

    /// Check if a 32x32 or 64x64 block matches intra prediction closely enough
    /// across Y, U, and V to emit as a zero-residual `skip = 1` block. On success,
    /// leaves the winning predictions in `self.scratch.{best_y_pred, u_pred, v_pred}`
    /// and returns the qualifying luma mode with lowest SAD.
    fn try_skip_large(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
    ) -> Option<IntraMode> {
        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.recon.coded_w / 2;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;

        // Tolerance scales gently with `base_q_idx` (0 at very low Q, up to ~3 at moderate Q).
        let max_err = (i32::from(self.base_q_idx) / 32).min(3);

        // Check chroma DC first so non-flat chroma bails out before 7 luma predictions.
        let u_edges = IntraEdges::gather(
            &self.recon.u,
            uv_stride,
            uv_stride,
            self.recon.coded_h / 2,
            uv_x,
            uv_y,
            uv_size,
        );
        u_edges.predict(IntraMode::Dc, &mut self.scratch.u_pred[..area_uv]);
        if block_err_stats(
            &self.src.u,
            uv_stride,
            uv_x,
            uv_y,
            uv_size,
            &self.scratch.u_pred[..area_uv],
        )
        .1 > max_err
        {
            return None;
        }

        let v_edges = IntraEdges::gather(
            &self.recon.v,
            uv_stride,
            uv_stride,
            self.recon.coded_h / 2,
            uv_x,
            uv_y,
            uv_size,
        );
        v_edges.predict(IntraMode::Dc, &mut self.scratch.v_pred[..area_uv]);
        if block_err_stats(
            &self.src.v,
            uv_stride,
            uv_x,
            uv_y,
            uv_size,
            &self.scratch.v_pred[..area_uv],
        )
        .1 > max_err
        {
            return None;
        }

        let y_edges = IntraEdges::gather(
            &self.recon.y,
            self.recon.coded_w,
            self.recon.coded_w,
            self.recon.coded_h,
            x,
            y,
            size,
        );
        let mut best_mode = None;
        let mut best_sad = u64::MAX;
        for &mode in &IntraMode::LUMA_CANDIDATES {
            y_edges.predict(mode, &mut self.scratch.pred[..area_y]);
            let (sad, peak) = block_err_stats(
                &self.src.y,
                self.src.coded_w,
                x,
                y,
                size,
                &self.scratch.pred[..area_y],
            );
            if peak <= max_err && sad < best_sad {
                best_sad = sad;
                best_mode = Some(mode);
                self.scratch.best_y_pred[..area_y].copy_from_slice(&self.scratch.pred[..area_y]);
            }
        }
        best_mode
    }

    /// Split 16x16 to 8x8 when sub-blocks have noticeably different luma content.
    fn has_high_detail_16x16(&self, mi_col: usize, mi_row: usize) -> bool {
        let x = mi_col * 4;
        let y = mi_row * 4;
        let stride = self.src.coded_w;
        let mut min_v = 255u8;
        let mut max_v = 0u8;
        for r in 0..16 {
            let row = &self.src.y[(y + r) * stride + x..(y + r) * stride + x + 16];
            for &px in row {
                min_v = min_v.min(px);
                max_v = max_v.max(px);
            }
        }
        // Only split high-contrast blocks (e.g., text/UI edges) to keep coding fast & sharp.
        usize::from(max_v - min_v) > 32
    }

    /// Compute AV1 §8.3.2 `is_inter` context (`0..4`).
    #[inline]
    fn intra_inter_ctx(&self, mi_col: usize, mi_row: usize) -> usize {
        let above = (mi_row > 0).then(|| self.above_is_inter[mi_col]);
        let left = (mi_col > 0).then(|| self.left_is_inter[mi_row & 15]);
        match (above, left) {
            (Some(a), Some(l)) => match (a, l) {
                (false, false) => 3,
                (true, true) => 0,
                _ => 1,
            },
            (Some(n), None) | (None, Some(n)) => 2 * usize::from(!n),
            (None, None) => 0,
        }
    }

    /// Write `drl_mode` bits selecting `target_idx` starting at list position
    /// `first` (`0` for `NEWMV`, `1` for `NEARMV`, AV1 §5.11.26).
    fn write_drl(&mut self, stack: &MvStack, first: usize, target_idx: usize) {
        for pos in first..first + 2 {
            if stack.count > pos + 1 {
                let keep_going = target_idx > pos;
                self.enc
                    .encode_bool(keep_going, &mut self.cdfs.drl[stack.drl_ctx(pos)]);
                if !keep_going {
                    break;
                }
            }
        }
    }

    /// Write `is_inter = 1`, `single_ref = LAST_FRAME`, and the optimal single-ref
    /// inter mode (`GLOBALMV`, `NEARESTMV`, `NEARMV`, or `NEWMV`) for `mv`.
    /// Returns whether `NEWMV` was coded (needed for `NewMvCount` in later neighbors).
    fn write_inter_mv_header(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        mv: Mv,
    ) -> bool {
        let ii_ctx = self.intra_inter_ctx(mi_col, mi_row);
        self.enc
            .encode_bool(true, &mut self.cdfs.intra_inter[ii_ctx]);

        // `single_ref = LAST_FRAME` (`p1 = 0`, `p3 = 0`, `p4 = 0`).
        // Since all inter blocks in this encoder reference `LAST_FRAME`, the count
        // of forward/`LAST` neighbor refs is `0` (ctx = 1) or `>= 1` (ctx = 2).
        let has_inter_neighbor = (mi_row > 0 && self.above_is_inter[mi_col])
            || (mi_col > 0 && self.left_is_inter[mi_row & 15]);
        let ref_ctx = if has_inter_neighbor { 2 } else { 1 };
        self.enc
            .encode_bool(false, &mut self.cdfs.single_ref[ref_ctx][0]); // single_ref_p1
        self.enc
            .encode_bool(false, &mut self.cdfs.single_ref[ref_ctx][2]); // single_ref_p3
        self.enc
            .encode_bool(false, &mut self.cdfs.single_ref[ref_ctx][3]); // single_ref_p4

        let stack = self
            .motion_grid
            .find_mv_stack(mi_col, mi_row, size_mi, &self.decoded);

        if mv.is_zero() {
            // `GLOBALMV` (`new_mv = 1`, `zero_mv = 0`).
            self.enc
                .encode_bool(true, &mut self.cdfs.new_mv[stack.new_mv_ctx]);
            self.enc.encode_bool(false, &mut self.cdfs.zero_mv[0]);
            return false;
        }

        self.mv_blocks_coded += 1;

        // `NEARESTMV` (`stack.vector(0) == mv`): zero MV delta bits.
        if stack.count > 0 && stack.vector(0) == mv {
            self.enc
                .encode_bool(true, &mut self.cdfs.new_mv[stack.new_mv_ctx]);
            self.enc.encode_bool(true, &mut self.cdfs.zero_mv[0]);
            self.enc
                .encode_bool(false, &mut self.cdfs.ref_mv[stack.ref_mv_ctx]);
            return false;
        }

        // `NEARMV` (`stack.vector(idx) == mv` for `idx in 1..stack.count.min(4)`).
        if let Some(near_idx) = (1..stack.count.min(4)).find(|&idx| stack.vector(idx) == mv) {
            self.enc
                .encode_bool(true, &mut self.cdfs.new_mv[stack.new_mv_ctx]);
            self.enc.encode_bool(true, &mut self.cdfs.zero_mv[0]);
            self.enc
                .encode_bool(true, &mut self.cdfs.ref_mv[stack.ref_mv_ctx]);
            self.write_drl(&stack, 1, near_idx);
            return false;
        }

        // `NEWMV`: pick the DRL predictor in `0..=2` minimizing L1 pixel delta.
        let max_drl = stack.count.clamp(1, 3);
        let mut best_idx = 0usize;
        let mut best_cost = i32::MAX;
        for idx in 0..max_drl {
            let pred = stack.vector(idx);
            let dr = mv.row_px() - pred.row_px();
            let dc = mv.col_px() - pred.col_px();
            if dr.abs() <= MAX_MV_PIXELS && dc.abs() <= MAX_MV_PIXELS {
                let cost = dr.abs() + dc.abs();
                if cost < best_cost {
                    best_cost = cost;
                    best_idx = idx;
                }
            }
        }
        let pred = stack.vector(best_idx);
        let dr = mv.row_px() - pred.row_px();
        let dc = mv.col_px() - pred.col_px();
        debug_assert!(dr.abs() <= MAX_MV_PIXELS && dc.abs() <= MAX_MV_PIXELS);

        self.enc
            .encode_bool(false, &mut self.cdfs.new_mv[stack.new_mv_ctx]);
        self.write_drl(&stack, 0, best_idx);
        write_mv_diff(&mut self.enc, &mut self.cdfs, dr, dc);
        true
    }

    /// Emit an inter `SKIP` leaf block of any in-bounds square size (`8x8`..=`64x64`)
    /// with motion vector `mv`. For `Mv::ZERO`, performs zero pixel reads/writes
    /// (`self.recon` already holds `LAST_FRAME`). For non-zero `mv`, writes the
    /// predicted samples (already in `self.scratch` when `pred_ready` is true) into
    /// `self.recon`.
    fn encode_inter_mv_skip_leaf(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        mv: Mv,
        pred_ready: bool,
    ) {
        debug_assert!(self.is_inter_frame);
        debug_assert!(mi_col + size_mi <= self.mi_cols && mi_row + size_mi <= self.mi_rows);

        let skip_ctx = usize::from(mi_row > 0 && self.above_skip[mi_col])
            + usize::from(mi_col > 0 && self.left_skip[mi_row & 15]);
        self.enc.encode_bool(true, &mut self.cdfs.skip[skip_ctx]);
        let is_new_mv = self.write_inter_mv_header(mi_col, mi_row, size_mi, mv);

        if !mv.is_zero() {
            let size = size_mi * 4;
            let x = mi_col * 4;
            let y = mi_row * 4;
            let uv_size = size / 2;
            let uv_x = x / 2;
            let uv_y = y / 2;
            let uv_stride = self.recon.coded_w / 2;
            if !pred_ready {
                self.predict_inter_block_into_scratch(x, y, size, mv);
            }
            copy_pred_to_recon(
                &self.scratch.best_y_pred[..size * size],
                size,
                &mut self.recon.y,
                self.recon.coded_w,
                x,
                y,
            );
            copy_pred_to_recon(
                &self.scratch.u_pred[..uv_size * uv_size],
                uv_size,
                &mut self.recon.u,
                uv_stride,
                uv_x,
                uv_y,
            );
            copy_pred_to_recon(
                &self.scratch.v_pred[..uv_size * uv_size],
                uv_size,
                &mut self.recon.v,
                uv_stride,
                uv_x,
                uv_y,
            );
        }

        // Reset coefficient contexts (`reset_block_context()`, AV1 §5.11.5).
        self.reset_coeff_contexts(mi_col, mi_row, size_mi);

        // Record block state for later neighbors.
        self.palette.record_none(mi_col, mi_row, size_mi);
        self.record_block_state(mi_col, mi_row, size_mi, true, true, is_new_mv, mv, 0);
    }

    /// Encode a dirty `8x8` or `16x16` leaf block inside an inter frame, picking
    /// the best among `(0, 0)` inter skip, validated hint-MV inter skip/residual,
    /// `(0, 0)` inter DCT/WHT residual, intra screen-content palette mode, and
    /// intra directional/DC/Smooth/Paeth DCT.
    fn encode_dirty_inter_leaf(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) {
        debug_assert!(self.is_inter_frame && (size_mi == 2 || size_mi == 4));
        debug_assert!(mi_col + size_mi <= self.mi_cols && mi_row + size_mi <= self.mi_rows);

        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.recon.coded_w / 2;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;

        // 1. Measure `(0, 0)` inter prediction error against `LAST_FRAME`.
        let tol = i32::from(self.inter_skip_tolerance());
        let rf = self.ref_frame();
        let (inter_y_sad, inter_y_peak) =
            plane_diff_stats(&self.src.y, &rf.y, self.src.coded_w, x, y, size);
        let (_, inter_u_peak) =
            plane_diff_stats(&self.src.u, &rf.u, uv_stride, uv_x, uv_y, uv_size);
        let (_, inter_v_peak) =
            plane_diff_stats(&self.src.v, &rf.v, uv_stride, uv_x, uv_y, uv_size);

        if inter_y_peak <= tol && inter_u_peak <= tol && inter_v_peak <= tol {
            self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, Mv::ZERO, false);
            return;
        }

        // 1b. Evaluate any overlapping validated motion hints against `LAST_FRAME`.
        let mut chosen_mv = Mv::ZERO;
        let mut chosen_inter_y_sad = inter_y_sad;
        if !self.hints.is_empty() {
            let mut stack = None;
            let mut best_hint: Option<(Mv, u64)> = None;
            for hint in self.hints {
                if !hint.overlaps(x, y, size) {
                    continue;
                }
                let st = *stack.get_or_insert_with(|| {
                    self.motion_grid
                        .find_mv_stack(mi_col, mi_row, size_mi, &self.decoded)
                });
                if !self.hint_mv_usable(x, y, size, hint.mv, &st) {
                    continue;
                }
                self.predict_inter_block_into_scratch(x, y, size, hint.mv);
                let (hy_sad, hy_peak) = block_err_stats(
                    &self.src.y,
                    self.src.coded_w,
                    x,
                    y,
                    size,
                    &self.scratch.best_y_pred[..area_y],
                );
                let (_, hu_peak) = block_err_stats(
                    &self.src.u,
                    uv_stride,
                    uv_x,
                    uv_y,
                    uv_size,
                    &self.scratch.u_pred[..area_uv],
                );
                let (_, hv_peak) = block_err_stats(
                    &self.src.v,
                    uv_stride,
                    uv_x,
                    uv_y,
                    uv_size,
                    &self.scratch.v_pred[..area_uv],
                );
                if hy_peak <= tol && hu_peak <= tol && hv_peak <= tol {
                    self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, hint.mv, true);
                    return;
                }
                if best_hint.is_none_or(|(_, s)| hy_sad < s) {
                    best_hint = Some((hint.mv, hy_sad));
                }
            }
            if let Some((mv, hy_sad)) = best_hint
                && hy_sad + (area_y as u64) * 2 < inter_y_sad
            {
                chosen_mv = mv;
                chosen_inter_y_sad = hy_sad;
            }
        }

        // 2. When inter residual is non-trivial (e.g. uncovered background,
        // newly drawn text, or cursor flip), check screen-content palette and intra modes.
        if chosen_inter_y_sad > (area_y as u64) * 6 {
            let palette_cand = find_palette_candidate(
                &self.src.y,
                self.src.coded_w,
                &self.src.u,
                &self.src.v,
                uv_stride,
                x,
                y,
                size,
                self.base_q_idx,
            );

            // Exact crisp palette (0 distortion) clearly beats a large inter residual.
            if let Some(ref pal) = palette_cand
                && pal.y_peak == 0
            {
                self.encode_intra_leaf_resolved(mi_col, mi_row, size_mi, IntraMode::Dc, Some(pal));
                return;
            }

            let (best_intra_mode, best_intra_sad) = self.search_intra_luma(x, y, size, area_y);
            if let Some(ref pal) = palette_cand
                && palette_beats_intra(pal, best_intra_sad, area_y)
                && pal.y_sad * 2 < chosen_inter_y_sad
            {
                self.encode_intra_leaf_resolved(mi_col, mi_row, size_mi, IntraMode::Dc, Some(pal));
                return;
            }
            // Small 2/px bias toward inter to avoid mode churn on subtle changes.
            if best_intra_sad + (area_y as u64) * 2 < chosen_inter_y_sad {
                self.encode_intra_leaf_resolved(mi_col, mi_row, size_mi, best_intra_mode, None);
                return;
            }
        }

        // 3. Encode inter block (`chosen_mv`) with quantized DCT (or 4x4 WHT when lossless) residual.
        if chosen_mv.is_zero() {
            let rf = self.ref_frame.unwrap_or(self.recon);
            copy_recon_to_pred(
                &rf.y,
                rf.coded_w,
                x,
                y,
                size,
                &mut self.scratch.best_y_pred[..area_y],
            );
            copy_recon_to_pred(
                &rf.u,
                uv_stride,
                uv_x,
                uv_y,
                uv_size,
                &mut self.scratch.u_pred[..area_uv],
            );
            copy_recon_to_pred(
                &rf.v,
                uv_stride,
                uv_x,
                uv_y,
                uv_size,
                &mut self.scratch.v_pred[..area_uv],
            );
        } else {
            self.predict_inter_block_into_scratch(x, y, size, chosen_mv);
        }

        if self.lossless {
            debug_assert_eq!(size, 8);
            let mut y_sub_q = [[0i32; 16]; 4];
            let mut y_sub_eob = [0usize; 4];
            let mut any_nonzero = false;
            for sub in 0..4 {
                let sy_mi = sub / 2;
                let sx_mi = sub % 2;
                let sub_pred =
                    extract_4x4_from_8x8(&self.scratch.best_y_pred[..64], sx_mi * 4, sy_mi * 4);
                let eob = quantize_wht4(
                    &self.src.y,
                    self.src.coded_w,
                    x + sx_mi * 4,
                    y + sy_mi * 4,
                    &sub_pred,
                    &mut y_sub_q[sub],
                );
                y_sub_eob[sub] = eob;
                any_nonzero |= eob > 0;
            }
            let u_eob = quantize_wht4(
                &self.src.u,
                uv_stride,
                uv_x,
                uv_y,
                &self.scratch.u_pred[..16],
                &mut self.scratch.u_q[..16],
            );
            let v_eob = quantize_wht4(
                &self.src.v,
                uv_stride,
                uv_x,
                uv_y,
                &self.scratch.v_pred[..16],
                &mut self.scratch.v_q[..16],
            );
            if !any_nonzero && u_eob == 0 && v_eob == 0 {
                self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, chosen_mv, true);
                return;
            }

            let skip_ctx = usize::from(mi_row > 0 && self.above_skip[mi_col])
                + usize::from(mi_col > 0 && self.left_skip[mi_row & 15]);
            self.enc.encode_bool(false, &mut self.cdfs.skip[skip_ctx]);
            let is_new_mv = self.write_inter_mv_header(mi_col, mi_row, size_mi, chosen_mv);

            for sub in 0..4 {
                let sy_mi = sub / 2;
                let sx_mi = sub % 2;
                let sub_pred =
                    extract_4x4_from_8x8(&self.scratch.best_y_pred[..64], sx_mi * 4, sy_mi * 4);
                let mc = mi_col + sx_mi;
                let mr = (mi_row & 15) + sy_mi;
                code_and_reconstruct_wht4(
                    &mut self.enc,
                    &mut self.cdfs,
                    PlaneType::Luma,
                    true,
                    0,
                    false,
                    &mut self.above_coeff_y[mc..mc + 1],
                    &mut self.left_coeff_y[mr..mr + 1],
                    &y_sub_q[sub],
                    y_sub_eob[sub],
                    &sub_pred,
                    &mut self.recon.y,
                    self.recon.coded_w,
                    x + sx_mi * 4,
                    y + sy_mi * 4,
                );
            }
            self.code_and_reconstruct_wht4_uv(mi_col, mi_row, true, 0, u_eob, v_eob);
            self.tx_blocks_coded += 6;
            self.palette.record_none(mi_col, mi_row, size_mi);
            self.record_block_state(
                mi_col, mi_row, size_mi, false, true, is_new_mv, chosen_mv, 0,
            );
            return;
        }

        let y_tx = if size == 8 {
            TxSize::Tx8x8
        } else {
            TxSize::Tx16x16
        };
        let uv_tx = if uv_size == 4 {
            TxSize::Tx4x4
        } else {
            TxSize::Tx8x8
        };
        let y_eob = transform_and_quantize(
            y_tx,
            self.dc_q,
            self.ac_q,
            &self.src.y,
            self.src.coded_w,
            x,
            y,
            &self.scratch.best_y_pred[..area_y],
            &mut self.scratch.res,
            &mut self.scratch.coeffs,
            &mut self.scratch.y_q,
            &mut self.scratch.y_dq,
        );
        let u_eob = transform_and_quantize(
            uv_tx,
            self.dc_q,
            self.ac_q,
            &self.src.u,
            uv_stride,
            uv_x,
            uv_y,
            &self.scratch.u_pred[..area_uv],
            &mut self.scratch.res,
            &mut self.scratch.coeffs,
            &mut self.scratch.u_q,
            &mut self.scratch.u_dq,
        );
        let v_eob = transform_and_quantize(
            uv_tx,
            self.dc_q,
            self.ac_q,
            &self.src.v,
            uv_stride,
            uv_x,
            uv_y,
            &self.scratch.v_pred[..area_uv],
            &mut self.scratch.res,
            &mut self.scratch.coeffs,
            &mut self.scratch.v_q,
            &mut self.scratch.v_dq,
        );
        self.tx_blocks_coded += 3;

        if y_eob == 0 && u_eob == 0 && v_eob == 0 {
            self.encode_inter_mv_skip_leaf(mi_col, mi_row, size_mi, chosen_mv, true);
            return;
        }

        let skip_ctx = usize::from(mi_row > 0 && self.above_skip[mi_col])
            + usize::from(mi_col > 0 && self.left_skip[mi_row & 15]);
        self.enc.encode_bool(false, &mut self.cdfs.skip[skip_ctx]);
        let is_new_mv = self.write_inter_mv_header(mi_col, mi_row, size_mi, chosen_mv);

        self.code_and_reconstruct_lossy_yuv(
            mi_col, mi_row, size_mi, true, 0, y_tx, uv_tx, y_eob, u_eob, v_eob,
        );

        self.palette.record_none(mi_col, mi_row, size_mi);
        self.record_block_state(
            mi_col, mi_row, size_mi, false, true, is_new_mv, chosen_mv, 0,
        );
    }

    /// Evaluate the 7 luma intra candidates into `self.scratch.best_y_pred`,
    /// returning `(best_mode, best_sad)`.
    fn search_intra_luma(
        &mut self,
        x: usize,
        y: usize,
        size: usize,
        area_y: usize,
    ) -> (IntraMode, u64) {
        let y_edges = IntraEdges::gather(
            &self.recon.y,
            self.recon.coded_w,
            self.recon.coded_w,
            self.recon.coded_h,
            x,
            y,
            size,
        );
        let mut best_y_mode = IntraMode::Dc;
        let mut best_y_sad = u64::MAX;
        for &mode in &IntraMode::LUMA_CANDIDATES {
            y_edges.predict(mode, &mut self.scratch.pred[..area_y]);
            let (sad, _) = block_err_stats(
                &self.src.y,
                self.src.coded_w,
                x,
                y,
                size,
                &self.scratch.pred[..area_y],
            );
            if sad < best_y_sad {
                best_y_sad = sad;
                best_y_mode = mode;
                self.scratch.best_y_pred[..area_y].copy_from_slice(&self.scratch.pred[..area_y]);
            }
        }
        (best_y_mode, best_y_sad)
    }

    /// Encode and reconstruct one square intra leaf block (`size_mi` in `{2, 4, 8, 16}`),
    /// usable in both keyframes and inter frames (with screen-content palette support).
    fn encode_intra_leaf(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        precomputed_skip: Option<IntraMode>,
    ) {
        debug_assert!(mi_col + size_mi <= self.mi_cols && mi_row + size_mi <= self.mi_rows);

        if let Some(mode) = precomputed_skip {
            self.write_intra_block(mi_col, mi_row, size_mi, mode, None, true);
            return;
        }

        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_stride = self.recon.coded_w / 2;
        let area_y = size * size;

        let (best_y_mode, best_y_sad) = self.search_intra_luma(x, y, size, area_y);

        // Try screen-content palette mode on non-flat 8x8 and 16x16 blocks.
        let chosen_palette = if best_y_sad > (area_y as u64) * 2 {
            find_palette_candidate(
                &self.src.y,
                self.src.coded_w,
                &self.src.u,
                &self.src.v,
                uv_stride,
                x,
                y,
                size,
                self.base_q_idx,
            )
            .filter(|pal| palette_beats_intra(pal, best_y_sad, area_y))
        } else {
            None
        };

        let final_mode = if chosen_palette.is_some() {
            IntraMode::Dc
        } else {
            best_y_mode
        };
        self.encode_intra_leaf_resolved(
            mi_col,
            mi_row,
            size_mi,
            final_mode,
            chosen_palette.as_ref(),
        );
    }

    /// Prepare chroma (and palette if chosen) predictions for an already-selected
    /// intra mode (`self.scratch.best_y_pred` already holds non-palette Y prediction
    /// when `palette` is `None`), then write syntax and reconstruct.
    fn encode_intra_leaf_resolved(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        best_y_mode: IntraMode,
        palette: Option<&PaletteCandidate>,
    ) {
        let size = size_mi * 4;
        let uv_size = size / 2;
        let uv_x = mi_col * 2;
        let uv_y = mi_row * 2;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;

        if let Some(pal) = palette {
            predict_palette(
                &pal.y,
                &pal.y_map,
                size,
                &mut self.scratch.best_y_pred[..area_y],
            );
            if pal.u.is_active() {
                predict_palette(
                    &pal.u,
                    &pal.uv_map,
                    uv_size,
                    &mut self.scratch.u_pred[..area_uv],
                );
                predict_palette(
                    &pal.v,
                    &pal.uv_map,
                    uv_size,
                    &mut self.scratch.v_pred[..area_uv],
                );
            } else {
                self.predict_chroma_dc(uv_x, uv_y, uv_size, area_uv);
            }
        } else {
            self.predict_chroma_dc(uv_x, uv_y, uv_size, area_uv);
        }

        self.write_intra_block(mi_col, mi_row, size_mi, best_y_mode, palette, false);
    }

    fn predict_chroma_dc(&mut self, uv_x: usize, uv_y: usize, uv_size: usize, area_uv: usize) {
        let uv_stride = self.recon.coded_w / 2;
        let u_edges = IntraEdges::gather(
            &self.recon.u,
            uv_stride,
            uv_stride,
            self.recon.coded_h / 2,
            uv_x,
            uv_y,
            uv_size,
        );
        u_edges.predict(IntraMode::Dc, &mut self.scratch.u_pred[..area_uv]);

        let v_edges = IntraEdges::gather(
            &self.recon.v,
            uv_stride,
            uv_stride,
            self.recon.coded_h / 2,
            uv_x,
            uv_y,
            uv_size,
        );
        v_edges.predict(IntraMode::Dc, &mut self.scratch.v_pred[..area_uv]);
    }

    fn write_intra_block(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        best_y_mode: IntraMode,
        palette: Option<&PaletteCandidate>,
        precomputed_skip: bool,
    ) {
        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.recon.coded_w / 2;
        let uv_mode = IntraMode::Dc;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;

        let y_pal = palette.map_or(Palette::default(), |p| p.y);
        let u_pal = palette.map_or(Palette::default(), |p| p.u);
        let v_pal = palette.map_or(Palette::default(), |p| p.v);
        if y_pal.is_active() {
            self.palette_blocks_coded += 1;
        }

        // Transform & quantize into `self.scratch` (skipped large blocks bypass transforms).
        let mut y_tx = TxSize::Tx8x8;
        let mut uv_tx = TxSize::Tx4x4;
        let mut y_eob = 0usize;
        let mut u_eob = 0usize;
        let mut v_eob = 0usize;
        let skip = if precomputed_skip {
            true
        } else if self.lossless {
            debug_assert_eq!(size, 8);
            u_eob = quantize_wht4(
                &self.src.u,
                uv_stride,
                uv_x,
                uv_y,
                &self.scratch.u_pred[..16],
                &mut self.scratch.u_q[..16],
            );
            v_eob = quantize_wht4(
                &self.src.v,
                uv_stride,
                uv_x,
                uv_y,
                &self.scratch.v_pred[..16],
                &mut self.scratch.v_q[..16],
            );
            // If an exact Y palette matched every pixel, and chroma also has zero residual, skip!
            let pal_y_exact = palette.is_some_and(|p| p.y_peak == 0);
            pal_y_exact && u_eob == 0 && v_eob == 0
        } else {
            y_tx = if size == 8 {
                TxSize::Tx8x8
            } else {
                TxSize::Tx16x16
            };
            uv_tx = if uv_size == 4 {
                TxSize::Tx4x4
            } else {
                TxSize::Tx8x8
            };
            // Skip Y forward DCT when an exact palette already matches every source pixel.
            let pal_y_exact = palette.is_some_and(|p| p.y_peak == 0);
            y_eob = if pal_y_exact {
                0
            } else {
                self.tx_blocks_coded += 1;
                transform_and_quantize(
                    y_tx,
                    self.dc_q,
                    self.ac_q,
                    &self.src.y,
                    self.src.coded_w,
                    x,
                    y,
                    &self.scratch.best_y_pred[..area_y],
                    &mut self.scratch.res,
                    &mut self.scratch.coeffs,
                    &mut self.scratch.y_q,
                    &mut self.scratch.y_dq,
                )
            };
            let pal_uv_exact = u_pal.is_active();
            if pal_uv_exact {
                u_eob = 0;
                v_eob = 0;
            } else {
                self.tx_blocks_coded += 2;
                u_eob = transform_and_quantize(
                    uv_tx,
                    self.dc_q,
                    self.ac_q,
                    &self.src.u,
                    uv_stride,
                    uv_x,
                    uv_y,
                    &self.scratch.u_pred[..area_uv],
                    &mut self.scratch.res,
                    &mut self.scratch.coeffs,
                    &mut self.scratch.u_q,
                    &mut self.scratch.u_dq,
                );
                v_eob = transform_and_quantize(
                    uv_tx,
                    self.dc_q,
                    self.ac_q,
                    &self.src.v,
                    uv_stride,
                    uv_x,
                    uv_y,
                    &self.scratch.v_pred[..area_uv],
                    &mut self.scratch.res,
                    &mut self.scratch.coeffs,
                    &mut self.scratch.v_q,
                    &mut self.scratch.v_dq,
                );
            }
            y_eob == 0 && u_eob == 0 && v_eob == 0
        };

        // Write block mode syntax (AV1 §5.11.5, §5.11.7, §5.11.22, §5.11.46).
        let skip_ctx = usize::from(mi_row > 0 && self.above_skip[mi_col])
            + usize::from(mi_col > 0 && self.left_skip[mi_row & 15]);
        self.enc.encode_bool(skip, &mut self.cdfs.skip[skip_ctx]);

        if self.is_inter_frame {
            let ii_ctx = self.intra_inter_ctx(mi_col, mi_row);
            self.enc
                .encode_bool(false, &mut self.cdfs.intra_inter[ii_ctx]);
            self.enc.encode_symbol(
                best_y_mode.symbol(),
                &mut self.cdfs.y_mode[size_group(size_mi)],
                13,
            );
        } else {
            let above_m = if mi_row > 0 {
                usize::from(INTRA_MODE_CONTEXT[usize::from(self.above_y_mode[mi_col])])
            } else {
                0
            };
            let left_m = if mi_col > 0 {
                usize::from(INTRA_MODE_CONTEXT[usize::from(self.left_y_mode[mi_row & 15])])
            } else {
                0
            };
            self.enc.encode_symbol(
                best_y_mode.symbol(),
                &mut self.cdfs.kf_y_mode[above_m][left_m],
                13,
            );
        }

        // Angle delta for directional modes (V_PRED = 1, H_PRED = 2) on blocks >= 8x8.
        // Symbol 3 represents `angle_delta = 0`.
        if best_y_mode.is_directional() {
            let ctx = best_y_mode.symbol() - IntraMode::Vertical.symbol();
            self.enc
                .encode_symbol(3, &mut self.cdfs.angle_delta[ctx], 7);
        }

        // Chroma mode (`has_chroma` is always true for blocks >= 8x8 in 4:2:0).
        let cfl_allowed = if self.lossless {
            uv_size == 4
        } else {
            size <= 32
        };
        let cfl_idx = usize::from(cfl_allowed);
        let uv_nsyms = if cfl_allowed { 14 } else { 13 };
        self.enc.encode_symbol(
            uv_mode.symbol(),
            &mut self.cdfs.uv_mode[cfl_idx][best_y_mode.symbol()],
            uv_nsyms,
        );

        // `palette_mode_info()` and `palette_tokens()` (coded for all intra blocks
        // 8x8..=64x64 when `allow_screen_content_tools = 1`, even if `skip = 1`).
        self.palette.write_mode_info(
            &mut self.enc,
            &mut self.cdfs,
            mi_col,
            mi_row,
            size_mi,
            best_y_mode == IntraMode::Dc,
            true,
            y_pal,
            u_pal,
            v_pal,
        );
        if let Some(pal) = palette {
            write_palette_tokens(
                &mut self.enc,
                &mut self.cdfs,
                size,
                y_pal,
                u_pal,
                &pal.y_map,
                &pal.uv_map,
            );
        }
        self.palette.record(mi_col, mi_row, size_mi, y_pal, u_pal);

        // Write coefficients and reconstruct into `self.recon`.
        if skip {
            copy_pred_to_recon(
                &self.scratch.best_y_pred[..area_y],
                size,
                &mut self.recon.y,
                self.recon.coded_w,
                x,
                y,
            );
            copy_pred_to_recon(
                &self.scratch.u_pred[..area_uv],
                uv_size,
                &mut self.recon.u,
                uv_stride,
                uv_x,
                uv_y,
            );
            copy_pred_to_recon(
                &self.scratch.v_pred[..area_uv],
                uv_size,
                &mut self.recon.v,
                uv_stride,
                uv_x,
                uv_y,
            );
            self.reset_coeff_contexts(mi_col, mi_row, size_mi);
        } else if !self.lossless {
            self.code_and_reconstruct_lossy_yuv(
                mi_col,
                mi_row,
                size_mi,
                false,
                best_y_mode.symbol(),
                y_tx,
                uv_tx,
                y_eob,
                u_eob,
                v_eob,
            );
        } else {
            // Lossless 8x8: four 4x4 WHTs for Y (from palette prediction if active,
            // otherwise sequentially predicted from reconstructed neighbors per AV1 §7.11.2),
            // then 4x4 U and V.
            for sub in 0..4 {
                let sy_mi = sub / 2;
                let sx_mi = sub % 2;
                let sx = x + sx_mi * 4;
                let sy = y + sy_mi * 4;
                let sub_pred = if y_pal.is_active() {
                    extract_4x4_from_8x8(&self.scratch.best_y_pred[..64], sx_mi * 4, sy_mi * 4)
                } else {
                    let sub_edges = IntraEdges::gather(
                        &self.recon.y,
                        self.recon.coded_w,
                        self.recon.coded_w,
                        self.recon.coded_h,
                        sx,
                        sy,
                        4,
                    );
                    let mut p = [0u8; 16];
                    sub_edges.predict(best_y_mode, &mut p);
                    p
                };
                let mut q = [0i32; 16];
                let eob = quantize_wht4(&self.src.y, self.src.coded_w, sx, sy, &sub_pred, &mut q);
                let mc = mi_col + sx_mi;
                let mr = (mi_row & 15) + sy_mi;
                code_and_reconstruct_wht4(
                    &mut self.enc,
                    &mut self.cdfs,
                    PlaneType::Luma,
                    false,
                    best_y_mode.symbol(),
                    false,
                    &mut self.above_coeff_y[mc..mc + 1],
                    &mut self.left_coeff_y[mr..mr + 1],
                    &q,
                    eob,
                    &sub_pred,
                    &mut self.recon.y,
                    self.recon.coded_w,
                    sx,
                    sy,
                );
            }

            self.code_and_reconstruct_wht4_uv(
                mi_col,
                mi_row,
                false,
                best_y_mode.symbol(),
                u_eob,
                v_eob,
            );
            self.tx_blocks_coded += 6;
        }

        // Update neighbor maps across the block's MI span.
        self.record_block_state(
            mi_col,
            mi_row,
            size_mi,
            skip,
            false,
            false,
            Mv::ZERO,
            best_y_mode as u8,
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal YUV lossy coding helper"
    )]
    fn code_and_reconstruct_lossy_yuv(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        is_inter: bool,
        y_mode: usize,
        y_tx: TxSize,
        uv_tx: TxSize,
        y_eob: usize,
        u_eob: usize,
        v_eob: usize,
    ) {
        let size = size_mi * 4;
        let x = mi_col * 4;
        let y = mi_row * 4;
        let uv_size = size / 2;
        let uv_x = x / 2;
        let uv_y = y / 2;
        let uv_stride = self.recon.coded_w / 2;
        let area_y = size * size;
        let area_uv = uv_size * uv_size;
        let uv_mi_col = mi_col / 2;
        let uv_mi_row = (mi_row & 15) / 2;
        let uv_mi_size = size_mi / 2;

        code_and_reconstruct_lossy(
            &mut self.enc,
            &mut self.cdfs,
            y_tx,
            PlaneType::Luma,
            is_inter,
            y_mode,
            &mut self.above_coeff_y[mi_col..mi_col + size_mi],
            &mut self.left_coeff_y[mi_row & 15..(mi_row & 15) + size_mi],
            &self.scratch.y_q,
            &self.scratch.y_dq,
            y_eob,
            &self.scratch.best_y_pred[..area_y],
            &mut self.recon.y,
            self.recon.coded_w,
            x,
            y,
        );
        code_and_reconstruct_lossy(
            &mut self.enc,
            &mut self.cdfs,
            uv_tx,
            PlaneType::Chroma,
            is_inter,
            y_mode,
            &mut self.above_coeff_u[uv_mi_col..uv_mi_col + uv_mi_size],
            &mut self.left_coeff_u[uv_mi_row..uv_mi_row + uv_mi_size],
            &self.scratch.u_q,
            &self.scratch.u_dq,
            u_eob,
            &self.scratch.u_pred[..area_uv],
            &mut self.recon.u,
            uv_stride,
            uv_x,
            uv_y,
        );
        code_and_reconstruct_lossy(
            &mut self.enc,
            &mut self.cdfs,
            uv_tx,
            PlaneType::Chroma,
            is_inter,
            y_mode,
            &mut self.above_coeff_v[uv_mi_col..uv_mi_col + uv_mi_size],
            &mut self.left_coeff_v[uv_mi_row..uv_mi_row + uv_mi_size],
            &self.scratch.v_q,
            &self.scratch.v_dq,
            v_eob,
            &self.scratch.v_pred[..area_uv],
            &mut self.recon.v,
            uv_stride,
            uv_x,
            uv_y,
        );
    }

    fn code_and_reconstruct_wht4_uv(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        is_inter: bool,
        y_mode: usize,
        u_eob: usize,
        v_eob: usize,
    ) {
        let uv_x = mi_col * 2;
        let uv_y = mi_row * 2;
        let uv_stride = self.recon.coded_w / 2;
        let uv_mi_col = mi_col / 2;
        let uv_mi_row = (mi_row & 15) / 2;

        let u_pred_arr: [u8; 16] = self.scratch.u_pred[..16].try_into().unwrap();
        code_and_reconstruct_wht4(
            &mut self.enc,
            &mut self.cdfs,
            PlaneType::Chroma,
            is_inter,
            y_mode,
            true,
            &mut self.above_coeff_u[uv_mi_col..uv_mi_col + 1],
            &mut self.left_coeff_u[uv_mi_row..uv_mi_row + 1],
            &self.scratch.u_q[..16],
            u_eob,
            &u_pred_arr,
            &mut self.recon.u,
            uv_stride,
            uv_x,
            uv_y,
        );
        let v_pred_arr: [u8; 16] = self.scratch.v_pred[..16].try_into().unwrap();
        code_and_reconstruct_wht4(
            &mut self.enc,
            &mut self.cdfs,
            PlaneType::Chroma,
            is_inter,
            y_mode,
            true,
            &mut self.above_coeff_v[uv_mi_col..uv_mi_col + 1],
            &mut self.left_coeff_v[uv_mi_row..uv_mi_row + 1],
            &self.scratch.v_q[..16],
            v_eob,
            &v_pred_arr,
            &mut self.recon.v,
            uv_stride,
            uv_x,
            uv_y,
        );
    }

    fn reset_coeff_contexts(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) {
        let uv_mi_col = mi_col / 2;
        let uv_mi_row = (mi_row & 15) / 2;
        let uv_mi_size = size_mi / 2;
        self.above_coeff_y[mi_col..mi_col + size_mi].fill(0);
        self.left_coeff_y[mi_row & 15..(mi_row & 15) + size_mi].fill(0);
        self.above_coeff_u[uv_mi_col..uv_mi_col + uv_mi_size].fill(0);
        self.left_coeff_u[uv_mi_row..uv_mi_row + uv_mi_size].fill(0);
        self.above_coeff_v[uv_mi_col..uv_mi_col + uv_mi_size].fill(0);
        self.left_coeff_v[uv_mi_row..uv_mi_row + uv_mi_size].fill(0);
    }

    #[allow(clippy::too_many_arguments, reason = "neighbor state update fields")]
    fn record_block_state(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        skip: bool,
        is_inter: bool,
        is_new_mv: bool,
        mv: Mv,
        y_mode: u8,
    ) {
        let bsl = size_mi.ilog2() as u8;
        let row = mi_row & 15;
        self.above_part_w_log2[mi_col..mi_col + size_mi].fill(bsl);
        self.left_part_h_log2[row..row + size_mi].fill(bsl);
        self.above_skip[mi_col..mi_col + size_mi].fill(skip);
        self.left_skip[row..row + size_mi].fill(skip);
        self.above_is_inter[mi_col..mi_col + size_mi].fill(is_inter);
        self.left_is_inter[row..row + size_mi].fill(is_inter);
        self.above_y_mode[mi_col..mi_col + size_mi].fill(y_mode);
        self.left_y_mode[row..row + size_mi].fill(y_mode);
        if self.is_inter_frame {
            self.motion_grid
                .fill(mi_col, mi_row, size_mi, is_inter, is_new_mv, mv);
            self.decoded.mark(mi_col, mi_row, size_mi);
        }
    }
}

/// Decide whether a palette candidate outperforms standard directional/DC intra prediction.
#[inline]
fn palette_beats_intra(pal: &PaletteCandidate, best_intra_sad: u64, area_y: usize) -> bool {
    if pal.y_peak == 0 {
        // Exact 2..=8 color match (crisp desktop text/UI): zero distortion beats lossy DCT.
        best_intra_sad >= (area_y as u64) * 3
    } else {
        // Quantized anti-aliased text palette must reduce prediction error by >2x.
        pal.y_sad * 2 < best_intra_sad
    }
}

fn extract_4x4_from_8x8(block8: &[u8], sx: usize, sy: usize) -> [u8; 16] {
    let mut out = [0u8; 16];
    for r in 0..4 {
        out[r * 4..r * 4 + 4].copy_from_slice(&block8[(sy + r) * 8 + sx..(sy + r) * 8 + sx + 4]);
    }
    out
}

#[allow(clippy::too_many_arguments, reason = "internal plane coding helper")]
fn code_and_reconstruct_lossy(
    enc: &mut RangeEncoder,
    cdfs: &mut FrameCdfs,
    tx: TxSize,
    plane: PlaneType,
    is_inter: bool,
    y_mode: usize,
    above_ctx: &mut [u8],
    left_ctx: &mut [u8],
    q: &[i32],
    dq: &[i32],
    eob: usize,
    pred: &[u8],
    recon: &mut [u8],
    stride: usize,
    x: usize,
    y: usize,
) {
    let ctx = write_txb(
        enc, cdfs, tx, plane, is_inter, y_mode, false, true, above_ctx, left_ctx, q, eob,
    );
    above_ctx.fill(ctx);
    left_ctx.fill(ctx);
    if eob == 0 {
        copy_pred_to_recon(pred, tx.side(), recon, stride, x, y);
    } else {
        inverse_dct_add(tx, dq, pred, &mut recon[y * stride + x..], stride);
    }
}

#[allow(clippy::too_many_arguments, reason = "internal plane coding helper")]
fn code_and_reconstruct_wht4(
    enc: &mut RangeEncoder,
    cdfs: &mut FrameCdfs,
    plane: PlaneType,
    is_inter: bool,
    y_mode: usize,
    tx_fills_block: bool,
    above_ctx: &mut [u8],
    left_ctx: &mut [u8],
    q: &[i32],
    eob: usize,
    pred: &[u8; 16],
    recon: &mut [u8],
    stride: usize,
    x: usize,
    y: usize,
) {
    let ctx = write_txb(
        enc,
        cdfs,
        TxSize::Tx4x4,
        plane,
        is_inter,
        y_mode,
        true,
        tx_fills_block,
        above_ctx,
        left_ctx,
        q,
        eob,
    );
    above_ctx.fill(ctx);
    left_ctx.fill(ctx);
    if eob == 0 {
        copy_pred_to_recon(pred, 4, recon, stride, x, y);
    } else {
        let dq: [i32; 16] = std::array::from_fn(|i| q[i] * 4);
        inverse_wht4x4_add(&dq, pred, &mut recon[y * stride + x..], stride);
    }
}

#[allow(clippy::too_many_arguments, reason = "internal scratch buffer helper")]
fn transform_and_quantize(
    tx: TxSize,
    dc_q: i32,
    ac_q: i32,
    src: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    pred: &[u8],
    res: &mut [i16; 256],
    coeffs: &mut [i32; 256],
    qcoeffs: &mut [i32; 256],
    dqcoeffs: &mut [i32; 256],
) -> usize {
    let n = tx.side();
    let area = tx.area();
    for r in 0..n {
        let srow = &src[(y + r) * stride + x..(y + r) * stride + x + n];
        let prow = &pred[r * n..r * n + n];
        for c in 0..n {
            res[r * n + c] = i16::from(srow[c]) - i16::from(prow[c]);
        }
    }
    forward_dct(tx, &res[..area], &mut coeffs[..area]);

    for i in 0..area {
        let is_dc = i == 0;
        let qstep = if is_dc { dc_q } else { ac_q };
        let q = quantize(coeffs[i], qstep, 0, is_dc);
        qcoeffs[i] = q;
        dqcoeffs[i] = dequantize(q, qstep, 0);
    }
    find_eob(tx, &qcoeffs[..area])
}

fn quantize_wht4(
    src: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    pred: &[u8],
    out_q: &mut [i32],
) -> usize {
    let mut res = [0i16; 16];
    for r in 0..4 {
        for c in 0..4 {
            res[r * 4 + c] =
                i16::from(src[(y + r) * stride + (x + c)]) - i16::from(pred[r * 4 + c]);
        }
    }
    let mut q = [0i32; 16];
    forward_wht4x4(&res, &mut q);
    out_q[..16].copy_from_slice(&q);
    find_eob(TxSize::Tx4x4, &q)
}

fn copy_pred_to_recon(
    pred: &[u8],
    size: usize,
    recon: &mut [u8],
    stride: usize,
    x: usize,
    y: usize,
) {
    for r in 0..size {
        recon[(y + r) * stride + x..(y + r) * stride + x + size]
            .copy_from_slice(&pred[r * size..r * size + size]);
    }
}

fn copy_recon_to_pred(
    recon: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    size: usize,
    pred: &mut [u8],
) {
    for r in 0..size {
        pred[r * size..r * size + size]
            .copy_from_slice(&recon[(y + r) * stride + x..(y + r) * stride + x + size]);
    }
}

fn planes_match_within(
    a: &[u8],
    b: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    size: usize,
    tol: u8,
) -> bool {
    planes_match_offset_within(a, b, stride, x, y, x, y, size, tol)
}

fn blocks_match_within(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    size: usize,
    tol: u8,
) -> bool {
    for r in 0..size {
        let ra = &a[r * a_stride..r * a_stride + size];
        let rb = &b[r * b_stride..r * b_stride + size];
        if tol == 0 {
            if ra != rb {
                return false;
            }
        } else {
            for c in 0..size {
                if ra[c].abs_diff(rb[c]) > tol {
                    return false;
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments, reason = "offset plane block comparison")]
fn planes_match_offset_within(
    a: &[u8],
    b: &[u8],
    stride: usize,
    ax: usize,
    ay: usize,
    bx: usize,
    by: usize,
    size: usize,
    tol: u8,
) -> bool {
    blocks_match_within(
        &a[ay * stride + ax..],
        stride,
        &b[by * stride + bx..],
        stride,
        size,
        tol,
    )
}

fn pred_matches_within(
    src: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    size: usize,
    pred: &[u8],
    tol: u8,
) -> bool {
    blocks_match_within(&src[y * stride + x..], stride, pred, size, size, tol)
}

/// Compute `(sad, max_abs_err)` between two `size x size` blocks with independent strides.
fn rect_err_stats(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize, size: usize) -> (u64, i32) {
    let mut sad = 0u64;
    let mut max_err = 0i32;
    for r in 0..size {
        let ra = &a[r * a_stride..r * a_stride + size];
        let rb = &b[r * b_stride..r * b_stride + size];
        for c in 0..size {
            let err = ra[c].abs_diff(rb[c]);
            sad += u64::from(err);
            let err_i = i32::from(err);
            if err_i > max_err {
                max_err = err_i;
            }
        }
    }
    (sad, max_err)
}

fn plane_diff_stats(
    a: &[u8],
    b: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    size: usize,
) -> (u64, i32) {
    let off = y * stride + x;
    rect_err_stats(&a[off..], stride, &b[off..], stride, size)
}

/// Partition choice for an in-bounds square block.
enum PartitionChoice {
    Split,
    IntraLeaf,
    IntraSkipLarge(IntraMode),
    InterSkip,
    InterMvSkip(Mv),
    DirtyInterLeaf,
}

/// Compute `(sad, max_abs_err)` between `src` block at `(x, y)` and contiguous `pred`.
fn block_err_stats(
    src: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    size: usize,
    pred: &[u8],
) -> (u64, i32) {
    rect_err_stats(&src[y * stride + x..], stride, pred, size, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_superblocks_skip_xrgb_conversion_and_transforms() {
        let mut enc = Encoder::new(Config::default()).unwrap();
        assert_eq!(enc.superblock_cols(), 20);
        assert_eq!(enc.superblock_rows(), 13);
        assert_eq!(enc.dirty_mask_words(), DEFAULT_DIRTY_MASK_WORDS);

        let w = DEFAULT_WIDTH as usize;
        let h = DEFAULT_HEIGHT as usize;
        let base_xrgb = vec![0x30u8; w * h * 4];
        enc.encode_keyframe_xrgb(&base_xrgb).unwrap();
        assert_eq!(enc.last_xrgb_converted_sbs, 260);

        // Static inter frame with all-zero dirty mask: 0 XRGB conversions and 0 transforms.
        let mut garbage_xrgb = vec![0xEEu8; w * h * 4];
        let zero_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
        let recon_before = enc.reconstructed().clone();
        enc.encode_inter_xrgb(&garbage_xrgb, &zero_mask).unwrap();
        assert_eq!(enc.last_xrgb_converted_sbs, 0);
        assert_eq!(enc.last_tx_blocks_coded, 0);
        assert_eq!(enc.reconstructed(), &recon_before);

        // Dirty exactly 2 superblocks: only those 2 SBs are converted from XRGB.
        let mut mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
        let sb_cols = enc.superblock_cols();
        for &(sb_c, sb_r) in &[(0usize, 0usize), (19, 12)] {
            let idx = sb_r * sb_cols + sb_c;
            mask[idx / 64] |= 1u64 << (idx % 64);
        }
        // Paint crisp 2-color text pattern in SB (0, 0) to also verify palette activation.
        for r in 0..64 {
            for c in 0..64 {
                let off = (r * w + c) * 4;
                let ink = ((r / 2 + c / 2) % 3 == 0) && (r % 8 < 5);
                let val = if ink { 240u8 } else { 20u8 };
                garbage_xrgb[off] = val;
                garbage_xrgb[off + 1] = val;
                garbage_xrgb[off + 2] = val;
            }
        }
        enc.encode_inter_xrgb(&garbage_xrgb, &mask).unwrap();
        assert_eq!(enc.last_xrgb_converted_sbs, 2);
        assert!(
            enc.last_palette_blocks_coded > 0,
            "expected AV1 palette mode on crisp 2-color dirty superblock"
        );
    }

    #[test]
    fn dirty_mask_and_reference_errors_are_reported() {
        let mut enc = Encoder::new(Config::default()).unwrap();
        let solid = Frame::new(DEFAULT_WIDTH, DEFAULT_HEIGHT).unwrap();
        let mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];

        assert!(matches!(
            enc.encode_inter(&solid, &mask),
            Err(Error::MissingReferenceFrame)
        ));
        assert!(matches!(
            enc.encode_inter_xrgb(&vec![0u8; 1280 * 800 * 4], &mask),
            Err(Error::MissingReferenceFrame)
        ));

        enc.encode_keyframe(&solid).unwrap();
        assert!(matches!(
            enc.encode_inter(&solid, &[0u64; 4]),
            Err(Error::InvalidDirtyMaskSize {
                expected_words: 5,
                actual_words: 4
            })
        ));
    }
}
