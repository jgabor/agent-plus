//! Single-tile AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks) intra keyframe
//! encoder with bit-exact internal reference frame reconstruction.

use crate::cdf::KeyframeCdfs;
use crate::coeff::{PlaneType, find_eob, write_txb};
use crate::intra::{IntraEdges, IntraMode};
use crate::obu::{write_keyframe_obu, write_sequence_header, write_temporal_delimiter};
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

const MAX_DIM: u32 = 4096;
/// Maximum superblocks in one AV1 tile (`MAX_TILE_AREA = 4096 * 2304`, AV1 §5.9.15).
const MAX_TILE_AREA_SB: u64 = (4096 / 64) * (2304 / 64);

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
        xrgb8888_to_i420(xrgb, frame.width, frame.height, &mut frame);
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

/// Convert `xrgb8888` (`[B, G, R, X]`) to full-range BT.709 YUV 4:2:0.
fn xrgb8888_to_i420(xrgb: &[u8], w: usize, h: usize, dst: &mut Frame) {
    let y_stride = dst.coded_w;
    let uv_stride = dst.coded_w / 2;

    // Full-range BT.709 (16-bit fixed-point weights):
    // Y =  0.2126 R + 0.7152 G + 0.0722 B
    // U = -0.1146 R - 0.3854 G + 0.5000 B + 128
    // V =  0.5000 R - 0.4542 G - 0.0458 B + 128
    for r in (0..h).step_by(2) {
        let row0 = r * w * 4;
        let row1 = (r + 1) * w * 4;
        for c in (0..w).step_by(2) {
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
    pad_plane(&mut dst.y, w, h, y_stride, dst.coded_h);
    pad_plane(&mut dst.u, w / 2, h / 2, uv_stride, dst.coded_h / 2);
    pad_plane(&mut dst.v, w / 2, h / 2, uv_stride, dst.coded_h / 2);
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

/// Pure-Rust AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks, 1 tile) encoder.
#[derive(Debug)]
pub struct Encoder {
    config: Config,
    reconstructed: Frame,
}

impl Encoder {
    /// Create a new AV1 encoder for `config`.
    pub fn new(config: Config) -> Result<Self, Error> {
        config.validate()?;
        let reconstructed = Frame::new(config.width, config.height)?;
        Ok(Self {
            config,
            reconstructed,
        })
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// The encoder's internal reconstructed reference frame from the most
    /// recently encoded frame.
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
        if src.width != self.config.width as usize || src.height != self.config.height as usize {
            return Err(Error::FrameDimensionsMismatch {
                expected_width: self.config.width,
                expected_height: self.config.height,
                actual_width: src.width as u32,
                actual_height: src.height as u32,
            });
        }

        let tile_bytes = self.encode_keyframe_tile(src);

        let mut out = Vec::with_capacity(64 + tile_bytes.len());
        write_temporal_delimiter(&mut out);
        write_sequence_header(&mut out, self.config.width, self.config.height);
        write_keyframe_obu(
            &mut out,
            self.config.width,
            self.config.height,
            self.config.base_q_idx,
            false,
            &tile_bytes,
        );
        Ok(out)
    }

    /// Convert a Wayland / virtio-gpu `xrgb8888` (`[B, G, R, X]`) buffer and
    /// encode it as an AV1 keyframe temporal unit.
    pub fn encode_keyframe_xrgb(&mut self, xrgb: &[u8]) -> Result<Vec<u8>, Error> {
        let frame = Frame::from_xrgb8888(self.config.width, self.config.height, xrgb)?;
        self.encode_keyframe(&frame)
    }

    fn encode_keyframe_tile(&mut self, src: &Frame) -> Vec<u8> {
        let mi_cols = self.reconstructed.coded_w / 4;
        let mi_rows = self.reconstructed.coded_h / 4;
        let mut state = TileState::new(
            self.config.base_q_idx,
            mi_cols,
            mi_rows,
            &mut self.reconstructed,
            src,
        );

        for sb_row in (0..mi_rows).step_by(16) {
            state.start_sb_row();
            for sb_col in (0..mi_cols).step_by(16) {
                state.encode_partition(sb_col, sb_row, 16);
            }
        }

        state.enc.finalize()
    }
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
    cdfs: Box<KeyframeCdfs>,
    scratch: Box<Scratch>,
    base_q_idx: u8,
    lossless: bool,
    dc_q: i32,
    ac_q: i32,
    mi_cols: usize,
    mi_rows: usize,
    recon: &'a mut Frame,
    src: &'a Frame,

    // Per-4x4-MI neighbor state for the tile.
    above_part_w_log2: Vec<u8>,
    left_part_h_log2: [u8; 16],
    above_skip: Vec<bool>,
    left_skip: [bool; 16],
    above_y_mode: Vec<u8>,
    left_y_mode: [u8; 16],

    // Per-4x4-unit coefficient entropy context (Y: 1 per MI; U/V: 1 per 2 MIs).
    above_coeff_y: Vec<u8>,
    left_coeff_y: [u8; 16],
    above_coeff_u: Vec<u8>,
    left_coeff_u: [u8; 8],
    above_coeff_v: Vec<u8>,
    left_coeff_v: [u8; 8],
}

impl<'a> TileState<'a> {
    fn new(
        base_q_idx: u8,
        mi_cols: usize,
        mi_rows: usize,
        recon: &'a mut Frame,
        src: &'a Frame,
    ) -> Self {
        let q = usize::from(base_q_idx);
        Self {
            enc: RangeEncoder::new(true),
            cdfs: KeyframeCdfs::new(base_q_idx),
            scratch: Scratch::new_boxed(),
            base_q_idx,
            lossless: base_q_idx == 0,
            dc_q: DC_QLOOKUP[q],
            ac_q: AC_QLOOKUP[q],
            mi_cols,
            mi_rows,
            recon,
            src,
            above_part_w_log2: vec![0; mi_cols],
            left_part_h_log2: [0; 16],
            above_skip: vec![false; mi_cols],
            left_skip: [false; 16],
            above_y_mode: vec![0; mi_cols],
            left_y_mode: [0; 16],
            above_coeff_y: vec![0; mi_cols],
            left_coeff_y: [0; 16],
            above_coeff_u: vec![0; mi_cols / 2],
            left_coeff_u: [0; 8],
            above_coeff_v: vec![0; mi_cols / 2],
            left_coeff_v: [0; 8],
        }
    }

    fn start_sb_row(&mut self) {
        self.left_part_h_log2.fill(0);
        self.left_skip.fill(false);
        self.left_y_mode.fill(0);
        self.left_coeff_y.fill(0);
        self.left_coeff_u.fill(0);
        self.left_coeff_v.fill(0);
    }

    /// Recursively partition a square block of `size_mi` x `size_mi` 4x4 MI units
    /// (`16` = 64x64, `8` = 32x32, `4` = 16x16, `2` = 8x8).
    fn encode_partition(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) {
        if mi_row >= self.mi_rows || mi_col >= self.mi_cols {
            return;
        }
        let half = size_mi / 2;
        let has_rows = mi_row + half < self.mi_rows;
        let has_cols = mi_col + half < self.mi_cols;

        // If neither bottom nor right half is in-bounds, AV1 implies PARTITION_SPLIT
        // with no symbol coded.
        if !has_rows && !has_cols {
            self.encode_partition(mi_col, mi_row, half);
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
                self.encode_partition(mi_col + dx, mi_row + dy, half);
            }
            return;
        }

        // Decide whether to split or code as a leaf block.
        let choice = self.choose_partition(mi_col, mi_row, size_mi);
        let sym = match choice {
            PartitionChoice::Split => PARTITION_SPLIT,
            PartitionChoice::Leaf | PartitionChoice::SkipLarge(_) => PARTITION_NONE,
        };
        let nsyms = if size_mi == 2 { 4 } else { 10 };
        self.enc
            .encode_symbol(sym, &mut self.cdfs.partition[p_ctx], nsyms);

        match choice {
            PartitionChoice::Split => {
                for &(dy, dx) in &[(0, 0), (0, half), (half, 0), (half, half)] {
                    self.encode_partition(mi_col + dx, mi_row + dy, half);
                }
            }
            PartitionChoice::Leaf => self.encode_leaf(mi_col, mi_row, size_mi, None),
            PartitionChoice::SkipLarge(mode) => {
                self.encode_leaf(mi_col, mi_row, size_mi, Some(mode));
            }
        }
    }

    /// Decide whether to split a square block `size_mi` (`16`, `8`, `4`, `2`).
    fn choose_partition(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
    ) -> PartitionChoice {
        // Any block that extends past the coded frame boundary must split down
        // to in-bounds square blocks (possible when `has_rows && has_cols` holds
        // on partial superblocks with coded dimension mod 64 in {24, 40, 48, 56}).
        if mi_col + size_mi > self.mi_cols || mi_row + size_mi > self.mi_rows {
            return PartitionChoice::Split;
        }
        if size_mi <= 2 {
            // Stop at 8x8 (never split to 4x4).
            return PartitionChoice::Leaf;
        }
        if self.lossless {
            // Lossless uses 4x4 WHT; coding at 8x8 keeps blocks compact and crisp.
            return PartitionChoice::Split;
        }
        if size_mi >= 8 {
            // 64x64 and 32x32 can be coded directly only when flat enough to skip
            // with zero residual (no 32x32 or 64x64 transform needed).
            return match self.try_skip_large(mi_col, mi_row, size_mi) {
                Some(mode) => PartitionChoice::SkipLarge(mode),
                None => PartitionChoice::Split,
            };
        }
        // For 16x16 (`size_mi == 4`): split to 8x8 if high detail (sharp desktop text/edges).
        if self.has_high_detail_16x16(mi_col, mi_row) {
            PartitionChoice::Split
        } else {
            PartitionChoice::Leaf
        }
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

    /// Encode and reconstruct one square leaf block (`size_mi` in `{2, 4, 8, 16}`).
    /// When `precomputed_skip` is `Some(mode)`, `self.scratch.{best_y_pred, u_pred, v_pred}`
    /// already hold the qualifying predictions for that 32x32/64x64 skip block.
    fn encode_leaf(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        precomputed_skip: Option<IntraMode>,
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

        // 1 & 2. Predict luma and chroma unless already computed by `try_skip_large`.
        let best_y_mode = if let Some(mode) = precomputed_skip {
            mode
        } else {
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
                    self.scratch.best_y_pred[..area_y]
                        .copy_from_slice(&self.scratch.pred[..area_y]);
                }
            }

            // Predict chroma using DC_PRED (guarantees DCT_DCT for chroma in AV1 §5.11.47).
            let u_edges = IntraEdges::gather(
                &self.recon.u,
                uv_stride,
                uv_stride,
                self.recon.coded_h / 2,
                uv_x,
                uv_y,
                uv_size,
            );
            u_edges.predict(uv_mode, &mut self.scratch.u_pred[..area_uv]);

            let v_edges = IntraEdges::gather(
                &self.recon.v,
                uv_stride,
                uv_stride,
                self.recon.coded_h / 2,
                uv_x,
                uv_y,
                uv_size,
            );
            v_edges.predict(uv_mode, &mut self.scratch.v_pred[..area_uv]);

            best_y_mode
        };

        // 3. Transform & quantize into `self.scratch` (skipped large blocks bypass transforms).
        let mut y_tx = TxSize::Tx8x8;
        let mut uv_tx = TxSize::Tx4x4;
        let mut y_eob = 0usize;
        let mut u_eob = 0usize;
        let mut v_eob = 0usize;
        let skip = if precomputed_skip.is_some() {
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
            false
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
            y_eob = transform_and_quantize(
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
            y_eob == 0 && u_eob == 0 && v_eob == 0
        };

        // 4. Write block mode syntax (AV1 §5.11.5, §5.11.24).
        let skip_ctx = usize::from(mi_row > 0 && self.above_skip[mi_col])
            + usize::from(mi_col > 0 && self.left_skip[mi_row & 15]);
        self.enc.encode_bool(skip, &mut self.cdfs.skip[skip_ctx]);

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

        // 5. Write coefficients and reconstruct into `self.recon`.
        let uv_mi_col = mi_col / 2;
        let uv_mi_row = (mi_row & 15) / 2;
        let uv_mi_size = size_mi / 2;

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
            self.above_coeff_y[mi_col..mi_col + size_mi].fill(0);
            self.left_coeff_y[mi_row & 15..(mi_row & 15) + size_mi].fill(0);
            self.above_coeff_u[uv_mi_col..uv_mi_col + uv_mi_size].fill(0);
            self.left_coeff_u[uv_mi_row..uv_mi_row + uv_mi_size].fill(0);
            self.above_coeff_v[uv_mi_col..uv_mi_col + uv_mi_size].fill(0);
            self.left_coeff_v[uv_mi_row..uv_mi_row + uv_mi_size].fill(0);
        } else if !self.lossless {
            code_and_reconstruct_lossy(
                &mut self.enc,
                &mut self.cdfs,
                y_tx,
                PlaneType::Luma,
                best_y_mode.symbol(),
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
                best_y_mode.symbol(),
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
                best_y_mode.symbol(),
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
        } else {
            // Lossless 8x8: four 4x4 WHTs for Y (each predicted sequentially from
            // reconstructed neighbors, matching AV1 §7.11.2), then 4x4 U and V.
            for sub in 0..4 {
                let sy_mi = sub / 2;
                let sx_mi = sub % 2;
                let sx = x + sx_mi * 4;
                let sy = y + sy_mi * 4;
                let sub_edges = IntraEdges::gather(
                    &self.recon.y,
                    self.recon.coded_w,
                    self.recon.coded_w,
                    self.recon.coded_h,
                    sx,
                    sy,
                    4,
                );
                let mut sub_pred = [0u8; 16];
                sub_edges.predict(best_y_mode, &mut sub_pred);
                let mut q = [0i32; 16];
                let eob = quantize_wht4(&self.src.y, self.src.coded_w, sx, sy, &sub_pred, &mut q);
                let mc = mi_col + sx_mi;
                let mr = (mi_row & 15) + sy_mi;
                code_and_reconstruct_wht4(
                    &mut self.enc,
                    &mut self.cdfs,
                    PlaneType::Luma,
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

            let u_pred_arr: [u8; 16] = self.scratch.u_pred[..16].try_into().unwrap();
            code_and_reconstruct_wht4(
                &mut self.enc,
                &mut self.cdfs,
                PlaneType::Chroma,
                best_y_mode.symbol(),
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
                best_y_mode.symbol(),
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

        // 6. Update neighbor maps across the block's MI span.
        let bsl = size_mi.ilog2() as u8;
        self.above_part_w_log2[mi_col..mi_col + size_mi].fill(bsl);
        self.left_part_h_log2[mi_row & 15..(mi_row & 15) + size_mi].fill(bsl);
        self.above_skip[mi_col..mi_col + size_mi].fill(skip);
        self.left_skip[mi_row & 15..(mi_row & 15) + size_mi].fill(skip);
        self.above_y_mode[mi_col..mi_col + size_mi].fill(best_y_mode as u8);
        self.left_y_mode[mi_row & 15..(mi_row & 15) + size_mi].fill(best_y_mode as u8);
    }
}

#[allow(clippy::too_many_arguments, reason = "internal plane coding helper")]
fn code_and_reconstruct_lossy(
    enc: &mut RangeEncoder,
    cdfs: &mut KeyframeCdfs,
    tx: TxSize,
    plane: PlaneType,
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
        enc, cdfs, tx, plane, y_mode, false, true, above_ctx, left_ctx, q, eob,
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
    cdfs: &mut KeyframeCdfs,
    plane: PlaneType,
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

/// Partition choice for an in-bounds square block.
enum PartitionChoice {
    Split,
    Leaf,
    SkipLarge(IntraMode),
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
    let mut sad = 0u64;
    let mut max_err = 0i32;
    for r in 0..size {
        let srow = &src[(y + r) * stride + x..(y + r) * stride + x + size];
        let prow = &pred[r * size..r * size + size];
        for c in 0..size {
            let err = srow[c].abs_diff(prow[c]);
            sad += u64::from(err);
            let err_i = i32::from(err);
            if err_i > max_err {
                max_err = err_i;
            }
        }
    }
    (sad, max_err)
}
