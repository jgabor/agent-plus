//! Per-tile motion grid, superblock decoded-unit tracking, exact AV1 §7.10.2
//! `find_mv_stack` derivation, integer MV difference coding (`force_integer_mv = 1`),
//! and AV1 §7.11.3.4 inter prediction (including exact 4:2:0 half-pel chroma filtering).

use crate::cdf::FrameCdfs;
use crate::range::RangeEncoder;

/// 32-row ring buffer height for 64x64 superblocks (covers the current 16-MI
/// superblock row plus the 6-MI lookback into the previous superblock row).
const RING_ROWS: usize = 32;
const RING_MASK: usize = RING_ROWS - 1;
/// Spare columns past `mi_cols` so block writes never need right-edge clipping.
const SPARE_COLS: usize = 16;

/// Longest reference MV list kept (AV1 `MAX_REF_MV_STACK_SIZE`).
pub(crate) const MAX_REF_MV_STACK_SIZE: usize = 8;
/// Weight bonus marking candidates from the nearest row/column (AV1 `REF_CAT_LEVEL`).
const REF_CAT_LEVEL: u16 = 640;
/// Outer rows/columns scanned (`MVREF_ROW_COLS`).
const MVREF_ROW_COLS: i32 = 3;
/// Motion vector border margin in 1/8-pel units (`MV_BORDER = 16 << 3`).
const MV_BORDER: i32 = 16 << 3;
/// Minimum candidates sought by `extend_single` (`MAX_MV_REF_CANDIDATES`).
const MAX_MV_REF_CANDIDATES: usize = 2;
/// Maximum integer pixel magnitude representable cleanly in AV1 (`[-2047, 2047]`).
pub(crate) const MAX_MV_PIXELS: i32 = 2047;

/// AV1 8-tap `EIGHTTAP` regular filter at half-pel position 8 (`size > 4`).
const REGULAR_8_HALF: [i32; 8] = [0, 2, -14, 76, 76, -14, 2, 0];
/// AV1 4-tap regular filter at half-pel position 8 (`size <= 4`).
const REGULAR_4_HALF: [i32; 8] = [0, 0, -12, 76, 76, -12, 0, 0];
/// Filter taps before center sample (`AV1_FILTER_BEFORE`).
const FILTER_BEFORE: isize = 3;

/// Motion vector in AV1 1/8-pel units (`(row, col)`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Mv {
    pub(crate) row: i16,
    pub(crate) col: i16,
}

impl Mv {
    pub(crate) const ZERO: Self = Self { row: 0, col: 0 };

    #[inline]
    pub(crate) fn from_pixels(row_px: i32, col_px: i32) -> Option<Self> {
        if row_px.abs() > MAX_MV_PIXELS || col_px.abs() > MAX_MV_PIXELS {
            return None;
        }
        Some(Self {
            row: (row_px * 8) as i16,
            col: (col_px * 8) as i16,
        })
    }

    #[inline]
    pub(crate) const fn is_zero(self) -> bool {
        self.row == 0 && self.col == 0
    }

    #[inline]
    pub(crate) const fn row_px(self) -> i32 {
        (self.row as i32) >> 3
    }

    #[inline]
    pub(crate) const fn col_px(self) -> i32 {
        (self.col as i32) >> 3
    }
}

/// Compact per-MI motion cell: `flags` packs `is_inter` (bit 7), `is_new_mv`
/// (bit 6), and `size_mi` (`2..=16`, bits 0..=4), alongside the 1/8-pel `mv`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MotionCell {
    flags: u8,
    mv: Mv,
}

impl MotionCell {
    const INTER_BIT: u8 = 0x80;
    const NEW_MV_BIT: u8 = 0x40;
    const SIZE_MASK: u8 = 0x1F;

    #[inline]
    const fn new(is_inter: bool, is_new_mv: bool, size_mi: usize, mv: Mv) -> Self {
        let mut flags = size_mi as u8;
        if is_inter {
            flags |= Self::INTER_BIT;
        }
        if is_new_mv {
            flags |= Self::NEW_MV_BIT;
        }
        Self { flags, mv }
    }

    #[inline]
    const fn is_inter(self) -> bool {
        (self.flags & Self::INTER_BIT) != 0
    }

    #[inline]
    const fn is_new_mv(self) -> bool {
        (self.flags & Self::NEW_MV_BIT) != 0
    }

    #[inline]
    const fn size_mi(self) -> i32 {
        (self.flags & Self::SIZE_MASK) as i32
    }
}

/// Bitmask tracking which 4x4 MI units within the current 64x64 superblock
/// have already been coded, matching AV1 §5.11.5 `BlockDecoded` for top-right
/// neighbor availability (`scan_point(-1, bw4)` in §7.10.2).
#[derive(Debug)]
pub(crate) struct DecodedUnits {
    rows: [u16; 16],
    sb_col: usize,
    sb_row: usize,
    mi_cols: usize,
    mi_rows: usize,
}

impl DecodedUnits {
    pub(crate) fn new(mi_cols: usize, mi_rows: usize) -> Self {
        Self {
            rows: [0; 16],
            sb_col: 0,
            sb_row: 0,
            mi_cols,
            mi_rows,
        }
    }

    pub(crate) fn start_superblock(&mut self, sb_col: usize, sb_row: usize) {
        self.sb_col = sb_col;
        self.sb_row = sb_row;
        self.rows.fill(0);
    }

    pub(crate) fn mark(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) {
        let col = mi_col - self.sb_col;
        let row = mi_row - self.sb_row;
        let width = size_mi.min(16 - col);
        let bits = (((1u32 << width) - 1) << col) as u16;
        for r in &mut self.rows[row..(row + size_mi).min(16)] {
            *r |= bits;
        }
    }

    /// Whether the 4x4 luma unit `(row, col)` has already been decoded in this tile.
    #[inline]
    pub(crate) fn luma_decoded(&self, row: isize, col: isize) -> bool {
        if row < 0 || col < 0 || col >= self.mi_cols as isize || row >= self.mi_rows as isize {
            return false;
        }
        let sb_row = self.sb_row as isize;
        let sb_col = self.sb_col as isize;
        if row < sb_row {
            return true;
        }
        if row >= sb_row + 16 {
            return false;
        }
        if col < sb_col {
            return true;
        }
        if col >= sb_col + 16 {
            return false;
        }
        (self.rows[(row - sb_row) as usize] & (1u16 << (col - sb_col))) != 0
    }
}

/// Reference MV stack and derived inter-mode contexts for one single-ref
/// `LAST_FRAME` block (AV1 §7.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MvStack {
    pub(crate) mvs: [Mv; MAX_REF_MV_STACK_SIZE],
    pub(crate) weights: [u16; MAX_REF_MV_STACK_SIZE],
    pub(crate) count: usize,
    pub(crate) new_mv_ctx: usize,
    pub(crate) ref_mv_ctx: usize,
}

impl MvStack {
    /// The MV at stack position `index`, or `Mv::ZERO` (`GLOBALMV`) past `count`.
    #[inline]
    pub(crate) fn vector(&self, index: usize) -> Mv {
        if index < self.count {
            self.mvs[index]
        } else {
            Mv::ZERO
        }
    }

    /// `DrlCtxStack` context for `drl_mode` at `index` (AV1 §7.10.3 / §8.3.2).
    #[inline]
    pub(crate) fn drl_ctx(&self, index: usize) -> usize {
        let strong = |i: usize| self.weights[i] >= REF_CAT_LEVEL;
        match (strong(index), strong(index + 1)) {
            (true, false) => 1,
            (false, false) => 2,
            _ => 0,
        }
    }
}

/// 32-row ring buffer storing per-MI `(is_inter, is_new_mv, size_mi, mv)` for
/// exact AV1 §7.10.2 `find_mv_stack` computation.
#[derive(Debug)]
pub(crate) struct MotionGrid {
    cells: Vec<MotionCell>,
    stride: usize,
    mi_cols: usize,
    mi_rows: usize,
}

impl MotionGrid {
    pub(crate) fn new(mi_cols: usize, mi_rows: usize) -> Self {
        let stride = mi_cols + SPARE_COLS;
        Self {
            cells: vec![MotionCell::default(); stride * RING_ROWS],
            stride,
            mi_cols,
            mi_rows,
        }
    }

    #[inline]
    fn at(&self, mi_row: usize, mi_col: usize) -> MotionCell {
        self.cells[(mi_row & RING_MASK) * self.stride + mi_col]
    }

    /// Record a square block of `size_mi x size_mi` 4x4 units at `(mi_col, mi_row)`.
    pub(crate) fn fill(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        is_inter: bool,
        is_new_mv: bool,
        mv: Mv,
    ) {
        let cell = MotionCell::new(is_inter, is_new_mv, size_mi, mv);
        for r in mi_row..mi_row + size_mi {
            let start = (r & RING_MASK) * self.stride + mi_col;
            self.cells[start..start + size_mi].fill(cell);
        }
    }

    /// Build the exact AV1 §7.10.2 `find_mv_stack` list and inter-mode contexts
    /// for a square `size_mi x size_mi` `LAST_FRAME` block (`size_mi` in `{2, 4, 8, 16}`,
    /// single tile, `use_ref_frame_mvs = 0`, `GLOBALMV = (0, 0)`).
    pub(crate) fn find_mv_stack(
        &self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        decoded: &DecodedUnits,
    ) -> MvStack {
        debug_assert!((2..=16).contains(&size_mi));
        let w4 = size_mi as i32;
        let max_row_offset = -(mi_row.min(6) as i32);
        let max_col_offset = -(mi_col.min(6) as i32);

        let mut scan = ScanState {
            mvs: [Mv::ZERO; MAX_REF_MV_STACK_SIZE],
            weights: [0; MAX_REF_MV_STACK_SIZE],
            count: 0,
            new_mv_count: 0,
        };

        let mut processed_rows = 0i32;
        let mut processed_cols = 0i32;
        let mut row_matches = 0u32;
        let mut col_matches = 0u32;

        // 1. Nearest row, nearest column, and top-right 8x8 neighbor.
        if max_row_offset != 0 {
            row_matches += self.scan_row(
                mi_row,
                mi_col,
                w4,
                -1,
                max_row_offset,
                &mut processed_rows,
                true,
                &mut scan,
            );
        }
        if max_col_offset != 0 {
            col_matches += self.scan_col(
                mi_row,
                mi_col,
                w4,
                -1,
                max_col_offset,
                &mut processed_cols,
                true,
                &mut scan,
            );
        }
        if decoded.luma_decoded(mi_row as isize - 1, (mi_col + size_mi) as isize) {
            row_matches += scan.add(self.at(mi_row - 1, mi_col + size_mi), 4, true);
        }

        let nearest_match = u32::from(row_matches > 0) + u32::from(col_matches > 0);
        let nearest_count = scan.count;
        for w in &mut scan.weights[..nearest_count] {
            *w += REF_CAT_LEVEL;
        }

        // 2. Outer area: top-left corner, then rows/cols -3 and -5.
        if mi_row > 0 && mi_col > 0 {
            row_matches += scan.add(self.at(mi_row - 1, mi_col - 1), 4, false);
        }
        for idx in 2..=MVREF_ROW_COLS {
            let off = -(idx << 1) + 1;
            if off.abs() <= max_row_offset.abs() && off.abs() > processed_rows {
                row_matches += self.scan_row(
                    mi_row,
                    mi_col,
                    w4,
                    off,
                    max_row_offset,
                    &mut processed_rows,
                    false,
                    &mut scan,
                );
            }
            if off.abs() <= max_col_offset.abs() && off.abs() > processed_cols {
                col_matches += self.scan_col(
                    mi_row,
                    mi_col,
                    w4,
                    off,
                    max_col_offset,
                    &mut processed_cols,
                    false,
                    &mut scan,
                );
            }
        }
        let ref_match = u32::from(row_matches > 0) + u32::from(col_matches > 0);

        // 3. Stable bubble sort within nearest and outer groups (order of equal weights is normative).
        sort_by_weight(&mut scan.mvs, &mut scan.weights, 0, nearest_count);
        sort_by_weight(&mut scan.mvs, &mut scan.weights, nearest_count, scan.count);

        // 4. Single-reference extra search (AV1 §7.10.2.10) when fewer than 2 candidates found.
        if scan.count < MAX_MV_REF_CANDIDATES {
            let span_c = size_mi.min(16).min(self.mi_cols - mi_col);
            let span_r = size_mi.min(16).min(self.mi_rows - mi_row);
            let mi_size = span_c.min(span_r);
            if max_row_offset != 0 {
                let mut idx = 0usize;
                while idx < mi_size && scan.count < MAX_MV_REF_CANDIDATES {
                    let cand = self.at(mi_row - 1, mi_col + idx);
                    if cand.is_inter() {
                        scan.push_unique(cand.mv, 2);
                    }
                    idx += cand.size_mi().max(1) as usize;
                }
            }
            if max_col_offset != 0 {
                let mut idx = 0usize;
                while idx < mi_size && scan.count < MAX_MV_REF_CANDIDATES {
                    let cand = self.at(mi_row + idx, mi_col - 1);
                    if cand.is_inter() {
                        scan.push_unique(cand.mv, 2);
                    }
                    idx += cand.size_mi().max(1) as usize;
                }
            }
        }

        // 5. Clamp every candidate to the block's reach (`clamp_mv_ref`, AV1 §7.10.2.13).
        for mv in &mut scan.mvs[..scan.count] {
            *mv = self.clamp_mv_ref(*mv, mi_col, mi_row, size_mi);
        }

        let (new_mv_ctx, ref_mv_ctx) = mode_contexts(nearest_match, ref_match, scan.new_mv_count);
        MvStack {
            mvs: scan.mvs,
            weights: scan.weights,
            count: scan.count,
            new_mv_ctx,
            ref_mv_ctx,
        }
    }

    #[allow(clippy::too_many_arguments, reason = "mirrors AV1 scan_row_mbmi state")]
    fn scan_row(
        &self,
        mi_row: usize,
        mi_col: usize,
        w4: i32,
        row_offset: i32,
        max_row_offset: i32,
        processed_rows: &mut i32,
        count_new: bool,
        scan: &mut ScanState,
    ) -> u32 {
        let end = w4.min(self.mi_cols as i32 - mi_col as i32).min(16);
        let col_offset = usize::from(row_offset.abs() > 1);
        let row = (mi_row as i32 + row_offset) as usize;
        let use_step_16 = w4 >= 16;
        let mut matches = 0u32;
        let mut i = 0i32;
        while i < end {
            let cell = self.at(row, mi_col + col_offset + i as usize);
            let cand_size = cell.size_mi();
            let mut len = w4.min(cand_size);
            if use_step_16 {
                len = len.max(4);
            } else if row_offset.abs() > 1 {
                len = len.max(2);
            }
            let mut weight = 2;
            if w4 >= 2 && w4 <= cand_size {
                let inc = (-max_row_offset + row_offset + 1).min(cand_size);
                weight = weight.max(inc);
                *processed_rows = inc - row_offset - 1;
            }
            matches += scan.add(cell, (len * weight) as u16, count_new);
            i += len;
        }
        matches
    }

    #[allow(clippy::too_many_arguments, reason = "mirrors AV1 scan_col_mbmi state")]
    fn scan_col(
        &self,
        mi_row: usize,
        mi_col: usize,
        h4: i32,
        col_offset: i32,
        max_col_offset: i32,
        processed_cols: &mut i32,
        count_new: bool,
        scan: &mut ScanState,
    ) -> u32 {
        let end = h4.min(self.mi_rows as i32 - mi_row as i32).min(16);
        let row_offset = usize::from(col_offset.abs() > 1);
        let col = (mi_col as i32 + col_offset) as usize;
        let use_step_16 = h4 >= 16;
        let mut matches = 0u32;
        let mut i = 0i32;
        while i < end {
            let cell = self.at(mi_row + row_offset + i as usize, col);
            let cand_size = cell.size_mi();
            let mut len = h4.min(cand_size);
            if use_step_16 {
                len = len.max(4);
            } else if col_offset.abs() > 1 {
                len = len.max(2);
            }
            let mut weight = 2;
            if h4 >= 2 && h4 <= cand_size {
                let inc = (-max_col_offset + col_offset + 1).min(cand_size);
                weight = weight.max(inc);
                *processed_cols = inc - col_offset - 1;
            }
            matches += scan.add(cell, (len * weight) as u16, count_new);
            i += len;
        }
        matches
    }

    #[inline]
    fn clamp_mv_ref(&self, mv: Mv, mi_col: usize, mi_row: usize, size_mi: usize) -> Mv {
        let px = |mi: i32| mi * 4 * 8;
        let to_left = -px(mi_col as i32);
        let to_right = px(self.mi_cols as i32 - size_mi as i32 - mi_col as i32);
        let to_top = -px(mi_row as i32);
        let to_bottom = px(self.mi_rows as i32 - size_mi as i32 - mi_row as i32);
        let block = px(size_mi as i32);
        Mv {
            row: i32::from(mv.row).clamp(to_top - block - MV_BORDER, to_bottom + block + MV_BORDER)
                as i16,
            col: i32::from(mv.col).clamp(to_left - block - MV_BORDER, to_right + block + MV_BORDER)
                as i16,
        }
    }
}

struct ScanState {
    mvs: [Mv; MAX_REF_MV_STACK_SIZE],
    weights: [u16; MAX_REF_MV_STACK_SIZE],
    count: usize,
    new_mv_count: u32,
}

impl ScanState {
    #[inline]
    fn add(&mut self, cand: MotionCell, weight: u16, count_new: bool) -> u32 {
        if !cand.is_inter() {
            return 0;
        }
        if let Some(i) = self.mvs[..self.count].iter().position(|&e| e == cand.mv) {
            self.weights[i] += weight;
        } else if self.count < MAX_REF_MV_STACK_SIZE {
            self.mvs[self.count] = cand.mv;
            self.weights[self.count] = weight;
            self.count += 1;
        }
        if cand.is_new_mv() && count_new {
            self.new_mv_count += 1;
        }
        1
    }

    #[inline]
    fn push_unique(&mut self, mv: Mv, weight: u16) {
        if self.count < MAX_REF_MV_STACK_SIZE && !self.mvs[..self.count].contains(&mv) {
            self.mvs[self.count] = mv;
            self.weights[self.count] = weight;
            self.count += 1;
        }
    }
}

fn sort_by_weight(
    mvs: &mut [Mv; MAX_REF_MV_STACK_SIZE],
    weights: &mut [u16; MAX_REF_MV_STACK_SIZE],
    start: usize,
    end: usize,
) {
    let mut len = end;
    while len > start {
        let mut last_swap = start;
        for idx in start + 1..len {
            if weights[idx - 1] < weights[idx] {
                weights.swap(idx - 1, idx);
                mvs.swap(idx - 1, idx);
                last_swap = idx;
            }
        }
        len = last_swap;
    }
}

fn mode_contexts(nearest_match: u32, ref_match: u32, new_mv_count: u32) -> (usize, usize) {
    match nearest_match {
        0 => {
            let new = usize::from(ref_match >= 1);
            let refmv = ref_match.min(2) as usize;
            (new, refmv)
        }
        1 => {
            let new = if new_mv_count > 0 { 2 } else { 3 };
            let refmv = match ref_match {
                0 => 0,
                1 => 3,
                _ => 4,
            };
            (new, refmv)
        }
        _ => {
            let new = if new_mv_count >= 1 { 4 } else { 5 };
            (new, 5)
        }
    }
}

/// Write an integer motion vector difference `(diff_row_px, diff_col_px)`
/// matching AV1 §5.11.32-33 (`force_integer_mv = 1`).
pub(crate) fn write_mv_diff(
    enc: &mut RangeEncoder,
    cdfs: &mut FrameCdfs,
    diff_row_px: i32,
    diff_col_px: i32,
) {
    let joint = (usize::from(diff_row_px != 0) << 1) | usize::from(diff_col_px != 0);
    enc.encode_symbol(joint, &mut cdfs.mv_joint, 4);
    if diff_row_px != 0 {
        write_mv_component(enc, cdfs, 0, diff_row_px);
    }
    if diff_col_px != 0 {
        write_mv_component(enc, cdfs, 1, diff_col_px);
    }
}

fn write_mv_component(enc: &mut RangeEncoder, cdfs: &mut FrameCdfs, comp: usize, diff_px: i32) {
    debug_assert!(diff_px != 0 && diff_px.abs() <= MAX_MV_PIXELS);
    let negative = diff_px < 0;
    let mag = diff_px.unsigned_abs();
    enc.encode_bool(negative, &mut cdfs.mv_sign[comp]);
    if mag <= 2 {
        enc.encode_symbol(0, &mut cdfs.mv_class[comp], 11);
        enc.encode_bool(mag == 2, &mut cdfs.mv_class0_bit[comp]);
    } else {
        let m = mag - 1;
        let class = (31 - m.leading_zeros()) as usize;
        let integer = m - (1u32 << class);
        enc.encode_symbol(class, &mut cdfs.mv_class[comp], 11);
        for (bit, cdf) in cdfs.mv_bits[comp].iter_mut().enumerate().take(class) {
            enc.encode_bool(((integer >> bit) & 1) != 0, cdf);
        }
    }
}

#[inline]
const fn round2(value: i32, bits: u32) -> i32 {
    (value + (1 << (bits - 1))) >> bits
}

/// Predict a `size x size` block from `ref_plane` (stride `ref_stride`, visible
/// bounds `plane_w x plane_h`) at `(x, y)` displaced by integer luma MV
/// `(mv_row_px, mv_col_px)` into contiguous `dst` (`size * size`), matching
/// AV1 §7.11.3.4 (`EIGHTTAP` regular filter, `force_integer_mv = 1`).
#[allow(
    clippy::too_many_arguments,
    reason = "AV1 inter prediction plane parameters"
)]
pub(crate) fn predict_inter_plane(
    ref_plane: &[u8],
    ref_stride: usize,
    plane_w: usize,
    plane_h: usize,
    x: usize,
    y: usize,
    size: usize,
    mv_row_px: i32,
    mv_col_px: i32,
    subsampled: bool,
    dst: &mut [u8],
) {
    debug_assert!(dst.len() >= size * size);
    debug_assert!(plane_w > 0 && plane_h > 0);

    let (int_x, int_y, frac_x, frac_y) = if subsampled {
        // Position in 1/16 chroma samples: `((x << 4) + ((2 * mv) >> 1)) = x * 16 + mv_px * 8`.
        let pos_x = (x as i32) * 16 + mv_col_px * 8;
        let pos_y = (y as i32) * 16 + mv_row_px * 8;
        (pos_x >> 4, pos_y >> 4, (pos_x & 15) != 0, (pos_y & 15) != 0)
    } else {
        (x as i32 + mv_col_px, y as i32 + mv_row_px, false, false)
    };

    let last_x = plane_w as isize - 1;
    let last_y = plane_h as isize - 1;

    // Fast integer-aligned copy (always taken for luma and for even-pel chroma MVs).
    if !frac_x && !frac_y {
        let rx0 = int_x as isize;
        let ry0 = int_y as isize;
        if rx0 >= 0
            && ry0 >= 0
            && rx0 + size as isize <= plane_w as isize
            && ry0 + size as isize <= plane_h as isize
        {
            let ux0 = rx0 as usize;
            let uy0 = ry0 as usize;
            for r in 0..size {
                let s = (uy0 + r) * ref_stride + ux0;
                dst[r * size..r * size + size].copy_from_slice(&ref_plane[s..s + size]);
            }
        } else {
            for r in 0..size {
                let sy = (ry0 + r as isize).clamp(0, last_y) as usize * ref_stride;
                let drow = &mut dst[r * size..r * size + size];
                for (c, out) in drow.iter_mut().enumerate() {
                    let sx = (rx0 + c as isize).clamp(0, last_x) as usize;
                    *out = ref_plane[sy + sx];
                }
            }
        }
        return;
    }

    // Half-pel chroma filtering (AV1 §7.11.3.4: 4-tap regular for `size <= 4`, 8-tap otherwise).
    let taps = if size <= 4 {
        &REGULAR_4_HALF
    } else {
        &REGULAR_8_HALF
    };
    let sample = |sy: isize, sx: isize| -> i32 {
        let cy = sy.clamp(0, last_y) as usize;
        let cx = sx.clamp(0, last_x) as usize;
        i32::from(ref_plane[cy * ref_stride + cx])
    };

    if frac_x && !frac_y {
        for r in 0..size {
            let sy = int_y as isize + r as isize;
            for c in 0..size {
                let base_x = int_x as isize + c as isize - FILTER_BEFORE;
                let mut sum = 0i32;
                for (k, &t) in taps.iter().enumerate() {
                    if t != 0 {
                        sum += t * sample(sy, base_x + k as isize);
                    }
                }
                let h = round2(sum, 3);
                dst[r * size + c] = round2(h, 4).clamp(0, 255) as u8;
            }
        }
    } else if !frac_x && frac_y {
        for r in 0..size {
            let base_y = int_y as isize + r as isize - FILTER_BEFORE;
            for c in 0..size {
                let sx = int_x as isize + c as isize;
                let mut sum = 0i32;
                for (k, &t) in taps.iter().enumerate() {
                    if t != 0 {
                        sum += t * sample(base_y + k as isize, sx);
                    }
                }
                dst[r * size + c] = round2(sum, 7).clamp(0, 255) as u8;
            }
        }
    } else {
        // Both horizontal and vertical half-pel: horizontal pass (`ROUND0 = 3`),
        // then vertical pass (`ROUND1 = 11`). Max chroma `size` is 32, so `39 * 32` fits on stack.
        debug_assert!(size <= 32);
        let h_rows = size + 7;
        let mut temp = [0i32; 39 * 32];
        for r in 0..h_rows {
            let sy = int_y as isize + r as isize - FILTER_BEFORE;
            for c in 0..size {
                let base_x = int_x as isize + c as isize - FILTER_BEFORE;
                let mut sum = 0i32;
                for (k, &t) in taps.iter().enumerate() {
                    if t != 0 {
                        sum += t * sample(sy, base_x + k as isize);
                    }
                }
                temp[r * size + c] = round2(sum, 3);
            }
        }
        for r in 0..size {
            for c in 0..size {
                let mut sum = 0i32;
                for (k, &t) in taps.iter().enumerate() {
                    if t != 0 {
                        sum += t * temp[(r + k) * size + c];
                    }
                }
                dst[r * size + c] = round2(sum, 11).clamp(0, 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_mv_context_covers_nearest_top_right_corner_and_outer_rows() {
        let mut grid = MotionGrid::new(32, 32);
        let mut decoded = DecodedUnits::new(32, 32);
        decoded.start_superblock(0, 0);

        // Origin (0, 0): no neighbors -> ctx 0.
        assert_eq!(grid.find_mv_stack(0, 0, 2, &decoded).new_mv_ctx, 0);

        // Fill (0, 0) as 8x8 inter, (2, 0) and (0, 2) as 8x8 intra.
        grid.fill(0, 0, 2, true, false, Mv::ZERO);
        decoded.mark(0, 0, 2);
        grid.fill(2, 0, 2, false, false, Mv::ZERO);
        decoded.mark(2, 0, 2);
        grid.fill(0, 2, 2, false, false, Mv::ZERO);
        decoded.mark(0, 2, 2);

        // At (2, 2): above (2, 1) and left (1, 2) are intra, top-right (4, 1) not decoded,
        // but top-left corner (1, 1) is inter -> nearest_match = 0, ref_match = 1 -> ctx 1.
        let s = grid.find_mv_stack(2, 2, 2, &decoded);
        assert_eq!(s.new_mv_ctx, 1);
        assert_eq!(s.ref_mv_ctx, 1);

        // Fill (4, 0) as 8x8 inter (already decoded).
        grid.fill(4, 0, 2, true, false, Mv::ZERO);
        decoded.mark(4, 0, 2);
        // Now at (2, 2): top-right corner (4, 1) IS decoded and inter -> nearest_match = 1 -> ctx 3.
        assert_eq!(grid.find_mv_stack(2, 2, 2, &decoded).new_mv_ctx, 3);

        // Make left neighbor (0, 2) inter with NEWMV -> both row and col match with new_mv_count > 0 -> ctx 4.
        // Top-right (4, 0) and top-left (0, 0) both carry Mv::ZERO (weight 644 + 4 = 648 > left's 644),
        // so Mv::ZERO sorts first and `mv` is second.
        let mv = Mv::from_pixels(-16, 24).unwrap();
        grid.fill(0, 2, 2, true, true, mv);
        let s = grid.find_mv_stack(2, 2, 2, &decoded);
        assert_eq!(s.new_mv_ctx, 4);
        assert_eq!(s.ref_mv_ctx, 5);
        assert_eq!(s.count, 2);
        assert_eq!(s.mvs[0], Mv::ZERO);
        assert_eq!(s.mvs[1], mv);
    }

    #[test]
    fn use_step_16_scans_every_4_mi_units_along_64x64_edges() {
        let mut grid = MotionGrid::new(32, 32);
        let mut decoded = DecodedUnits::new(32, 32);

        decoded.start_superblock(0, 0);
        for r in (0..16).step_by(2) {
            for c in (0..16).step_by(2) {
                let is_inter = !((c == 0 && r == 14) || (c == 14 && r == 0));
                grid.fill(c, r, 2, is_inter, false, Mv::ZERO);
                decoded.mark(c, r, 2);
            }
        }

        decoded.start_superblock(16, 0);
        assert_eq!(grid.find_mv_stack(16, 0, 16, &decoded).new_mv_ctx, 3);

        decoded.start_superblock(0, 16);
        assert_eq!(grid.find_mv_stack(0, 16, 16, &decoded).new_mv_ctx, 3);
    }
}
