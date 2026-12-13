//! Compact per-tile motion grid and superblock decoded-unit tracking for exact
//! AV1 §7.10.2 `NewMvContext` derivation when inter blocks use `LAST_FRAME` +
//! `GLOBALMV` `(0, 0)` and `use_ref_frame_mvs = 0`.

/// 32-row ring buffer height for 64x64 superblocks (covers the current 16-MI
/// superblock row plus the 6-MI lookback into the previous superblock row).
const RING_ROWS: usize = 32;
const RING_MASK: usize = RING_ROWS - 1;
/// Spare columns past `mi_cols` so block writes never need right-edge clipping.
const SPARE_COLS: usize = 16;

/// Packed 1-byte motion cell: bit 7 = `is_inter` (`LAST_FRAME`), bits 0..=4 = `size_mi` (`2..=16`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MotionCell(u8);

impl MotionCell {
    const INTER_BIT: u8 = 0x80;
    const SIZE_MASK: u8 = 0x1F;

    #[inline]
    const fn new(is_inter: bool, size_mi: usize) -> Self {
        Self((size_mi as u8) | if is_inter { Self::INTER_BIT } else { 0 })
    }

    #[inline]
    const fn is_inter(self) -> bool {
        (self.0 & Self::INTER_BIT) != 0
    }

    #[inline]
    const fn size_mi(self) -> i32 {
        (self.0 & Self::SIZE_MASK) as i32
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

/// 32-row ring buffer storing per-MI `(is_inter, size_mi)` for exact AV1
/// `NewMvContext` computation.
#[derive(Debug)]
pub(crate) struct MotionGrid {
    cells: Vec<MotionCell>,
    stride: usize,
}

impl MotionGrid {
    pub(crate) fn new(mi_cols: usize) -> Self {
        let stride = mi_cols + SPARE_COLS;
        Self {
            cells: vec![MotionCell::default(); stride * RING_ROWS],
            stride,
        }
    }

    #[inline]
    fn at(&self, mi_row: usize, mi_col: usize) -> MotionCell {
        self.cells[(mi_row & RING_MASK) * self.stride + mi_col]
    }

    /// Record a square block of `size_mi x size_mi` 4x4 units at `(mi_col, mi_row)`.
    pub(crate) fn fill(&mut self, mi_col: usize, mi_row: usize, size_mi: usize, is_inter: bool) {
        let cell = MotionCell::new(is_inter, size_mi);
        for r in mi_row..mi_row + size_mi {
            let start = (r & RING_MASK) * self.stride + mi_col;
            self.cells[start..start + size_mi].fill(cell);
        }
    }

    /// Compute AV1 §7.10.2.11 `NewMvContext` for a square `size_mi x size_mi`
    /// inter block (`size_mi` in `{2, 4, 8, 16}`) when every inter block in
    /// the frame uses `LAST_FRAME` + `GLOBALMV` (`new_mv_count == 0`).
    pub(crate) fn new_mv_context(
        &self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        decoded: &DecodedUnits,
    ) -> usize {
        debug_assert!((2..=16).contains(&size_mi));
        let w4 = size_mi as i32;
        let max_row_offset = -(mi_row.min(6) as i32);
        let max_col_offset = -(mi_col.min(6) as i32);

        let mut processed_rows = 0i32;
        let mut processed_cols = 0i32;
        let mut row_matched = false;
        let mut col_matched = false;

        if max_row_offset != 0 {
            row_matched |=
                self.scan_row(mi_row, mi_col, w4, -1, max_row_offset, &mut processed_rows);
        }
        if max_col_offset != 0 {
            col_matched |=
                self.scan_col(mi_row, mi_col, w4, -1, max_col_offset, &mut processed_cols);
        }
        if decoded.luma_decoded(mi_row as isize - 1, (mi_col + size_mi) as isize)
            && self.at(mi_row - 1, mi_col + size_mi).is_inter()
        {
            row_matched = true;
        }

        let nearest_match = usize::from(row_matched) + usize::from(col_matched);
        match nearest_match {
            // `new_mv_count == 0` always when all inter blocks use `GLOBALMV`.
            2 => 5,
            1 => 3,
            _ => {
                // `nearest_match == 0`: check top-left corner and outer rows/cols (-3, -5).
                if mi_row > 0 && mi_col > 0 && self.at(mi_row - 1, mi_col - 1).is_inter() {
                    return 1;
                }
                for idx in 2..=3i32 {
                    let off = -(idx << 1) + 1;
                    if off.abs() <= max_row_offset.abs()
                        && off.abs() > processed_rows
                        && self.scan_row(
                            mi_row,
                            mi_col,
                            w4,
                            off,
                            max_row_offset,
                            &mut processed_rows,
                        )
                    {
                        return 1;
                    }
                    if off.abs() <= max_col_offset.abs()
                        && off.abs() > processed_cols
                        && self.scan_col(
                            mi_row,
                            mi_col,
                            w4,
                            off,
                            max_col_offset,
                            &mut processed_cols,
                        )
                    {
                        return 1;
                    }
                }
                0
            }
        }
    }

    fn scan_row(
        &self,
        mi_row: usize,
        mi_col: usize,
        w4: i32,
        row_offset: i32,
        max_row_offset: i32,
        processed_rows: &mut i32,
    ) -> bool {
        let col_offset = usize::from(row_offset.abs() > 1);
        let row = (mi_row as i32 + row_offset) as usize;
        let use_step_16 = w4 >= 16;
        let mut matched = false;
        let mut i = 0i32;
        while i < w4 {
            let cell = self.at(row, mi_col + col_offset + i as usize);
            let cand_size = cell.size_mi();
            let mut len = w4.min(cand_size);
            if use_step_16 {
                // AV1 §7.10.2.2: `useStep16` steps by 16 luma pixels = 4 MI units.
                len = len.max(4);
            } else if row_offset.abs() > 1 {
                len = len.max(2);
            }
            if w4 <= cand_size {
                let inc = (-max_row_offset + row_offset + 1).min(cand_size);
                *processed_rows = inc - row_offset - 1;
            }
            if cell.is_inter() {
                matched = true;
            }
            i += len;
        }
        matched
    }

    fn scan_col(
        &self,
        mi_row: usize,
        mi_col: usize,
        h4: i32,
        col_offset: i32,
        max_col_offset: i32,
        processed_cols: &mut i32,
    ) -> bool {
        let row_offset = usize::from(col_offset.abs() > 1);
        let col = (mi_col as i32 + col_offset) as usize;
        let use_step_16 = h4 >= 16;
        let mut matched = false;
        let mut i = 0i32;
        while i < h4 {
            let cell = self.at(mi_row + row_offset + i as usize, col);
            let cand_size = cell.size_mi();
            let mut len = h4.min(cand_size);
            if use_step_16 {
                // AV1 §7.10.2.3: `useStep16` steps by 16 luma pixels = 4 MI units.
                len = len.max(4);
            } else if col_offset.abs() > 1 {
                len = len.max(2);
            }
            if h4 <= cand_size {
                let inc = (-max_col_offset + col_offset + 1).min(cand_size);
                *processed_cols = inc - col_offset - 1;
            }
            if cell.is_inter() {
                matched = true;
            }
            i += len;
        }
        matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_mv_context_covers_nearest_top_right_corner_and_outer_rows() {
        let mut grid = MotionGrid::new(32);
        let mut decoded = DecodedUnits::new(32, 32);
        decoded.start_superblock(0, 0);

        // Origin (0, 0): no neighbors -> ctx 0.
        assert_eq!(grid.new_mv_context(0, 0, 2, &decoded), 0);

        // Fill (0, 0) as 8x8 inter, (2, 0) and (0, 2) as 8x8 intra.
        grid.fill(0, 0, 2, true);
        decoded.mark(0, 0, 2);
        grid.fill(2, 0, 2, false);
        decoded.mark(2, 0, 2);
        grid.fill(0, 2, 2, false);
        decoded.mark(0, 2, 2);

        // At (2, 2): above (2, 1) and left (1, 2) are intra, top-right (4, 1) not decoded,
        // but top-left corner (1, 1) is inter -> nearest_match = 0, ref_match = 1 -> ctx 1.
        assert_eq!(grid.new_mv_context(2, 2, 2, &decoded), 1);

        // Fill (4, 0) as 8x8 inter (already decoded).
        grid.fill(4, 0, 2, true);
        decoded.mark(4, 0, 2);
        // Now at (2, 2): top-right corner (4, 1) IS decoded and inter -> nearest_match = 1 -> ctx 3.
        assert_eq!(grid.new_mv_context(2, 2, 2, &decoded), 3);

        // Make left neighbor (0, 2) inter too -> both row and col match -> nearest_match = 2 -> ctx 5.
        grid.fill(0, 2, 2, true);
        assert_eq!(grid.new_mv_context(2, 2, 2, &decoded), 5);
    }

    #[test]
    fn use_step_16_scans_every_4_mi_units_along_64x64_edges() {
        // AV1 §7.10.2.2/3: for 64x64 blocks (`w4 == 16`), `useStep16` steps by
        // 16 luma pixels = 4 MI units, NOT 16 MI units (64 pixels).
        let mut grid = MotionGrid::new(32);
        let mut decoded = DecodedUnits::new(32, 32);

        // Superblock (0, 0): fill with 8x8 inter blocks, EXCEPT bottom-left (0, 14)
        // and top-right (14, 0) are 8x8 intra blocks.
        decoded.start_superblock(0, 0);
        for r in (0..16).step_by(2) {
            for c in (0..16).step_by(2) {
                let is_inter = !((c == 0 && r == 14) || (c == 14 && r == 0));
                grid.fill(c, r, 2, is_inter);
                decoded.mark(c, r, 2);
            }
        }

        // Clean 64x64 superblock to the right at (16, 0):
        // Left column (col = 15) has intra at row 0..2, inter at row 2..16 -> must find inter at +4!
        decoded.start_superblock(16, 0);
        assert_eq!(grid.new_mv_context(16, 0, 16, &decoded), 3);

        // Clean 64x64 superblock below at (0, 16):
        // Above row (row = 15) has intra at col 0..2, inter at col 2..16 -> must find inter at +4!
        decoded.start_superblock(0, 16);
        assert_eq!(grid.new_mv_context(0, 16, 16, &decoded), 3);
    }
}
