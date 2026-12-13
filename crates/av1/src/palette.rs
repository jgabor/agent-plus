//! AV1 Main Profile screen-content palette mode encoder and selector
//! (AV1 §5.11.46 `palette_mode_info`, §5.11.49 `palette_tokens`, §5.11.50
//! `get_palette_color_context`, §7.11.4 `predict_palette`).

use crate::cdf::FrameCdfs;
use crate::range::RangeEncoder;

/// Maximum colors in an AV1 palette (`PALETTE_MAX_SIZE`).
pub(crate) const PALETTE_MAX_SIZE: usize = 8;
/// Minimum colors in an active AV1 palette (`PALETTE_MIN_SIZE`).
pub(crate) const PALETTE_MIN_SIZE: usize = 2;
/// `palette_size_*_minus_2` alphabet size (`2..=8`).
const PALETTE_SIZES: usize = 7;
/// `get_palette_cache()` skips the block above across a 64-sample row boundary (16 MIs).
const CACHE_ROW_UNITS: usize = 16;

const NEIGHBOURS: usize = 3;
const NEIGHBOUR_WEIGHTS: [u8; NEIGHBOURS] = [2, 1, 2];
const HASH_MULTIPLIERS: [u8; NEIGHBOURS] = [1, 2, 2];
const CONTEXT_OF_HASH: [u8; 9] = [0, 0, 0, 0, 0, 4, 3, 2, 1];

/// One plane's palette (8-bit samples).
/// `size == 0` means no palette; otherwise `size` is in `2..=8`.
/// Colors are sorted strictly ascending for luma and non-decreasing for U.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) size: u8,
    pub(crate) colors: [u8; PALETTE_MAX_SIZE],
}

impl Palette {
    #[inline]
    pub(crate) fn colors(&self) -> &[u8] {
        &self.colors[..usize::from(self.size)]
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.size >= PALETTE_MIN_SIZE as u8
    }
}

/// Candidate palette decision for one square block (8x8 or 16x16).
#[derive(Debug, Clone)]
pub(crate) struct PaletteCandidate {
    pub(crate) y: Palette,
    pub(crate) u: Palette,
    pub(crate) v: Palette,
    pub(crate) y_map: [u8; 256],
    pub(crate) uv_map: [u8; 64],
    pub(crate) y_sad: u64,
    pub(crate) y_peak: i32,
}

/// Per-tile neighbor palette state (above row and left 64x64 SB column).
pub(crate) struct PaletteState {
    above: Vec<[Palette; 2]>,
    left: [[Palette; 2]; 16],
}

impl PaletteState {
    pub(crate) fn new(mi_cols: usize) -> Self {
        Self {
            above: vec![[Palette::default(); 2]; mi_cols],
            left: [[Palette::default(); 2]; 16],
        }
    }

    pub(crate) fn start_sb_row(&mut self) {
        self.left.fill([Palette::default(); 2]);
    }

    /// Record a block's luma and U palettes over its MI span.
    pub(crate) fn record(
        &mut self,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        y: Palette,
        u: Palette,
    ) {
        let entry = [y, u];
        self.above[mi_col..mi_col + size_mi].fill(entry);
        let row = mi_row & 15;
        self.left[row..row + size_mi].fill(entry);
    }

    /// Record a block with no palettes (inter block or non-palette intra block).
    pub(crate) fn record_none(&mut self, mi_col: usize, mi_row: usize, size_mi: usize) {
        self.record(
            mi_col,
            mi_row,
            size_mi,
            Palette::default(),
            Palette::default(),
        );
    }

    /// Neighbor context for `has_palette_y` (`0..=2`).
    fn y_mode_ctx(&self, mi_col: usize, mi_row: usize) -> usize {
        let above = mi_row > 0 && self.above[mi_col][0].is_active();
        let left = mi_col > 0 && self.left[mi_row & 15][0].is_active();
        usize::from(above) + usize::from(left)
    }

    /// Build `get_palette_cache()` (AV1 §5.11.46): sorted unique merge of above
    /// (skipped when `mi_row % 16 == 0`) and left neighbor palettes.
    fn build_cache(
        &self,
        mi_col: usize,
        mi_row: usize,
        plane_kind: usize,
    ) -> ([u8; 2 * PALETTE_MAX_SIZE], usize) {
        let above = if mi_row > 0 && !mi_row.is_multiple_of(CACHE_ROW_UNITS) {
            self.above[mi_col][plane_kind].colors()
        } else {
            &[]
        };
        let left = if mi_col > 0 {
            self.left[mi_row & 15][plane_kind].colors()
        } else {
            &[]
        };
        let mut out = [0u8; 2 * PALETTE_MAX_SIZE];
        let mut len = 0usize;
        let (mut a, mut l) = (0usize, 0usize);
        while a < above.len() || l < left.len() {
            let val = if a == above.len() || (l < left.len() && left[l] < above[a]) {
                let v = left[l];
                l += 1;
                v
            } else {
                let v = above[a];
                if l < left.len() && left[l] == v {
                    l += 1;
                }
                a += 1;
                v
            };
            if len == 0 || out[len - 1] != val {
                out[len] = val;
                len += 1;
            }
        }
        (out, len)
    }

    /// Encode `palette_mode_info()` (AV1 §5.11.46) for an intra block of square
    /// size `size_mi` (`2` = 8x8, `4` = 16x16, `8` = 32x32, `16` = 64x64).
    #[allow(
        clippy::too_many_arguments,
        reason = "AV1 palette mode syntax parameters"
    )]
    pub(crate) fn write_mode_info(
        &self,
        enc: &mut RangeEncoder,
        cdfs: &mut FrameCdfs,
        mi_col: usize,
        mi_row: usize,
        size_mi: usize,
        y_dc: bool,
        uv_dc: bool,
        y_pal: Palette,
        u_pal: Palette,
        v_pal: Palette,
    ) {
        // Square block size context: (w_log2 + h_log2) - 6 = 2 * (size_mi.ilog2() + 2) - 6.
        let size_ctx = 2 * (size_mi.ilog2() as usize) - 2;

        if y_dc {
            let ctx = self.y_mode_ctx(mi_col, mi_row);
            let has_y = y_pal.is_active();
            enc.encode_bool(has_y, &mut cdfs.palette_y_mode[size_ctx][ctx]);
            if has_y {
                let n = usize::from(y_pal.size);
                enc.encode_symbol(
                    n - PALETTE_MIN_SIZE,
                    &mut cdfs.palette_y_size[size_ctx],
                    PALETTE_SIZES,
                );
                let (cache_buf, cache_len) = self.build_cache(mi_col, mi_row, 0);
                write_sorted_colors(enc, y_pal.colors(), &cache_buf[..cache_len], true);
            }
        }

        if uv_dc {
            let ctx = usize::from(y_dc && y_pal.is_active());
            let has_uv = u_pal.is_active();
            enc.encode_bool(has_uv, &mut cdfs.palette_uv_mode[ctx]);
            if has_uv {
                let n = usize::from(u_pal.size);
                debug_assert_eq!(u_pal.size, v_pal.size);
                enc.encode_symbol(
                    n - PALETTE_MIN_SIZE,
                    &mut cdfs.palette_uv_size[size_ctx],
                    PALETTE_SIZES,
                );
                let (cache_buf, cache_len) = self.build_cache(mi_col, mi_row, 1);
                write_sorted_colors(enc, u_pal.colors(), &cache_buf[..cache_len], false);
                write_v_colors(enc, v_pal.colors());
            }
        }
    }
}

/// Encode `palette_tokens()` (AV1 §5.11.49) for active luma and/or chroma palettes.
#[allow(
    clippy::too_many_arguments,
    reason = "AV1 palette token syntax parameters"
)]
pub(crate) fn write_palette_tokens(
    enc: &mut RangeEncoder,
    cdfs: &mut FrameCdfs,
    size: usize,
    y_pal: Palette,
    u_pal: Palette,
    y_map: &[u8],
    uv_map: &[u8],
) {
    if y_pal.is_active() {
        let n = usize::from(y_pal.size);
        write_map(
            enc,
            &mut cdfs.palette_y_color_index[n - PALETTE_MIN_SIZE],
            y_map,
            n,
            size,
        );
    }
    if u_pal.is_active() {
        let n = usize::from(u_pal.size);
        write_map(
            enc,
            &mut cdfs.palette_uv_color_index[n - PALETTE_MIN_SIZE],
            uv_map,
            n,
            size / 2,
        );
    }
}

/// Reconstruct a square `size x size` prediction buffer from a palette and index map (AV1 §7.11.4).
pub(crate) fn predict_palette(palette: &Palette, map: &[u8], size: usize, dst: &mut [u8]) {
    let area = size * size;
    for (out, &idx) in dst[..area].iter_mut().zip(&map[..area]) {
        *out = palette.colors[usize::from(idx)];
    }
}

/// Evaluate whether an 8x8 or 16x16 block is a strong candidate for AV1 palette
/// mode (exact 2..=8 colors for crisp desktop text/UI, or tight 1D quantized
/// palette for anti-aliased text). Returns `None` for flat blocks (`unique <= 1`)
/// or smooth/noisy blocks where DCT intra prediction is preferable.
#[allow(
    clippy::too_many_arguments,
    reason = "block source planes and coordinates"
)]
pub(crate) fn find_palette_candidate(
    y_src: &[u8],
    y_stride: usize,
    u_src: &[u8],
    v_src: &[u8],
    uv_stride: usize,
    x: usize,
    y: usize,
    size: usize,
    base_q_idx: u8,
) -> Option<PaletteCandidate> {
    debug_assert!(size == 8 || size == 16);
    let area = size * size;

    // 1. Histogram luma values in the block.
    let mut hist = [0u16; 256];
    let mut unique = 0usize;
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    for r in 0..size {
        let row = &y_src[(y + r) * y_stride + x..(y + r) * y_stride + x + size];
        for &px in row {
            if hist[usize::from(px)] == 0 {
                unique += 1;
            }
            hist[usize::from(px)] += 1;
            min_v = min_v.min(px);
            max_v = max_v.max(px);
        }
    }

    // Flat single-color blocks are cheaper with DC_PRED + skip.
    if unique < PALETTE_MIN_SIZE {
        return None;
    }

    let y_pal = if unique <= PALETTE_MAX_SIZE {
        let mut colors = [0u8; PALETTE_MAX_SIZE];
        let mut idx = 0usize;
        for (v, &cnt) in hist
            .iter()
            .enumerate()
            .take(usize::from(max_v) + 1)
            .skip(usize::from(min_v))
        {
            if cnt > 0 {
                colors[idx] = v as u8;
                idx += 1;
            }
        }
        Palette {
            size: idx as u8,
            colors,
        }
    } else if base_q_idx > 0 && usize::from(max_v - min_v) >= 48 && unique <= 48 {
        // High-contrast anti-aliased desktop text: quantize into up to 6 colors.
        quantize_luma_palette(&hist, min_v, max_v, area, 6)?
    } else {
        return None;
    };

    // Map each luma pixel to its nearest palette index and measure error.
    let mut y_map = [0u8; 256];
    let mut y_sad = 0u64;
    let mut y_peak = 0i32;
    let y_colors = y_pal.colors();
    let y_len = y_colors.len();
    for r in 0..size {
        let row = &y_src[(y + r) * y_stride + x..(y + r) * y_stride + x + size];
        for c in 0..size {
            let px = row[c];
            let mut best_i = 0usize;
            let mut best_d = px.abs_diff(y_colors[0]);
            for (i, &col) in y_colors.iter().enumerate().take(y_len).skip(1) {
                let d = px.abs_diff(col);
                if d < best_d {
                    best_d = d;
                    best_i = i;
                }
            }
            y_map[r * size + c] = best_i as u8;
            y_sad += u64::from(best_d);
            y_peak = y_peak.max(i32::from(best_d));
        }
    }

    // Reject lossy quantized palettes that don't fit cleanly.
    if unique > PALETTE_MAX_SIZE {
        let max_allowed_peak = (i32::from(base_q_idx) / 8).clamp(3, 12);
        if y_peak > max_allowed_peak || y_sad > (area as u64) * 3 {
            return None;
        }
    }

    // 2. Optional exact chroma palette when chroma has 2..=8 distinct (U, V) pairs.
    let (u_pal, v_pal, uv_map) =
        find_exact_uv_palette(u_src, v_src, uv_stride, x / 2, y / 2, size / 2);

    Some(PaletteCandidate {
        y: y_pal,
        u: u_pal,
        v: v_pal,
        y_map,
        uv_map,
        y_sad,
        y_peak,
    })
}

/// Fast 1D weighted k-means over a 256-bin histogram to find up to `k` sorted
/// strictly ascending luma palette colors.
fn quantize_luma_palette(
    hist: &[u16; 256],
    min_v: u8,
    max_v: u8,
    total_px: usize,
    k: usize,
) -> Option<Palette> {
    let k = k.clamp(PALETTE_MIN_SIZE, PALETTE_MAX_SIZE);
    let mut centroids = [0u8; PALETTE_MAX_SIZE];

    // Initialize centroids at evenly spaced quantiles (pinning endpoints for crisp ink/bg).
    centroids[0] = min_v;
    centroids[k - 1] = max_v;
    for (slot, centroid) in centroids.iter_mut().enumerate().take(k - 1).skip(1) {
        let target = (total_px * slot) / (k - 1);
        let mut acc = 0usize;
        let mut chosen = min_v;
        for (v, &cnt) in hist
            .iter()
            .enumerate()
            .take(usize::from(max_v) + 1)
            .skip(usize::from(min_v))
        {
            acc += usize::from(cnt);
            if acc >= target {
                chosen = v as u8;
                break;
            }
        }
        *centroid = chosen;
    }

    // Run 4 iterations of weighted Lloyd-Max refinement on active histogram bins.
    for _ in 0..4 {
        let mut sums = [0u32; PALETTE_MAX_SIZE];
        let mut counts = [0u32; PALETTE_MAX_SIZE];
        for (v, &raw_cnt) in hist
            .iter()
            .enumerate()
            .take(usize::from(max_v) + 1)
            .skip(usize::from(min_v))
        {
            let cnt = u32::from(raw_cnt);
            if cnt == 0 {
                continue;
            }
            let val = v as u8;
            let mut best = 0usize;
            let mut best_d = val.abs_diff(centroids[0]);
            for (i, &c) in centroids.iter().enumerate().take(k).skip(1) {
                let d = val.abs_diff(c);
                if d < best_d {
                    best_d = d;
                    best = i;
                }
            }
            sums[best] += cnt * v as u32;
            counts[best] += cnt;
        }
        let mut changed = false;
        for i in 0..k {
            if let Some(q) = (sums[i] + counts[i] / 2).checked_div(counts[i]) {
                let next = q as u8;
                if next != centroids[i] {
                    centroids[i] = next;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Sort and deduplicate to strictly ascending palette entries.
    let slice = &mut centroids[..k];
    slice.sort_unstable();
    let mut colors = [0u8; PALETTE_MAX_SIZE];
    let mut len = 0usize;
    for &c in slice.iter() {
        if len == 0 || colors[len - 1] != c {
            colors[len] = c;
            len += 1;
        }
    }
    if len < PALETTE_MIN_SIZE {
        return None;
    }
    Some(Palette {
        size: len as u8,
        colors,
    })
}

/// Find an exact `(U, V)` chroma palette if the `uv_size x uv_size` block has
/// `2..=8` distinct `(U, V)` pairs and non-trivial chroma contrast.
fn find_exact_uv_palette(
    u_src: &[u8],
    v_src: &[u8],
    uv_stride: usize,
    uv_x: usize,
    uv_y: usize,
    uv_size: usize,
) -> (Palette, Palette, [u8; 64]) {
    let mut pairs = [(0u8, 0u8); PALETTE_MAX_SIZE];
    let mut count = 0usize;
    let mut min_u = 255u8;
    let mut max_u = 0u8;
    let mut min_v = 255u8;
    let mut max_v = 0u8;

    for r in 0..uv_size {
        let u_row = &u_src[(uv_y + r) * uv_stride + uv_x..(uv_y + r) * uv_stride + uv_x + uv_size];
        let v_row = &v_src[(uv_y + r) * uv_stride + uv_x..(uv_y + r) * uv_stride + uv_x + uv_size];
        for c in 0..uv_size {
            let p = (u_row[c], v_row[c]);
            min_u = min_u.min(p.0);
            max_u = max_u.max(p.0);
            min_v = min_v.min(p.1);
            max_v = max_v.max(p.1);
            if !pairs[..count].contains(&p) {
                if count == PALETTE_MAX_SIZE {
                    return (Palette::default(), Palette::default(), [0; 64]);
                }
                pairs[count] = p;
                count += 1;
            }
        }
    }

    // Skip chroma palette if uniform or very low contrast (DC chroma is cheaper).
    if count < PALETTE_MIN_SIZE || (max_u - min_u).max(max_v - min_v) < 8 {
        return (Palette::default(), Palette::default(), [0; 64]);
    }

    pairs[..count].sort_unstable();
    let mut u_colors = [0u8; PALETTE_MAX_SIZE];
    let mut v_colors = [0u8; PALETTE_MAX_SIZE];
    for i in 0..count {
        u_colors[i] = pairs[i].0;
        v_colors[i] = pairs[i].1;
    }

    let mut uv_map = [0u8; 64];
    for r in 0..uv_size {
        let u_row = &u_src[(uv_y + r) * uv_stride + uv_x..(uv_y + r) * uv_stride + uv_x + uv_size];
        let v_row = &v_src[(uv_y + r) * uv_stride + uv_x..(uv_y + r) * uv_stride + uv_x + uv_size];
        for c in 0..uv_size {
            let p = (u_row[c], v_row[c]);
            let idx = pairs[..count].iter().position(|&q| q == p).unwrap();
            uv_map[r * uv_size + c] = idx as u8;
        }
    }

    (
        Palette {
            size: count as u8,
            colors: u_colors,
        },
        Palette {
            size: count as u8,
            colors: v_colors,
        },
        uv_map,
    )
}

/// `CeilLog2(x)` (AV1 §4.7).
#[inline]
fn ceil_log2(x: u32) -> u32 {
    if x < 2 {
        0
    } else {
        32 - (x - 1).leading_zeros()
    }
}

/// Encode `colors` (sorted ascending; strictly ascending if `is_luma`, non-decreasing for U)
/// against sorted unique `cache` (AV1 §5.11.46).
fn write_sorted_colors(enc: &mut RangeEncoder, colors: &[u8], cache: &[u8], is_luma: bool) {
    let n = colors.len();
    debug_assert!((PALETTE_MIN_SIZE..=PALETTE_MAX_SIZE).contains(&n));

    // Decide which cache entries to reuse (each cache entry may be used at most once).
    let mut used_from_cache = [false; PALETTE_MAX_SIZE];
    let mut cached_count = 0usize;
    let mut col_idx = 0usize;
    for &c in cache {
        if cached_count == n {
            break;
        }
        while col_idx < n && colors[col_idx] < c {
            col_idx += 1;
        }
        if col_idx < n && colors[col_idx] == c {
            enc.encode_bit(true);
            used_from_cache[col_idx] = true;
            cached_count += 1;
            col_idx += 1;
        } else {
            enc.encode_bit(false);
        }
    }

    let mut coded = [0u8; PALETTE_MAX_SIZE];
    let mut m = 0usize;
    for i in 0..n {
        if !used_from_cache[i] {
            coded[m] = colors[i];
            m += 1;
        }
    }

    if m == 0 {
        return;
    }

    let first = u32::from(coded[0]);
    enc.encode_literal(first, 8);
    if m < 2 {
        return;
    }

    let step = u32::from(is_luma);
    let init_range = if is_luma { 255 - first } else { 256 - first };

    // Choose the smallest `palette_num_extra_bits` in 0..=3 (5..=8 bits) that fits all deltas.
    let mut chosen_extra = 3u32;
    'search: for extra in 0..=3u32 {
        let mut bits = 5 + extra;
        let mut range = init_range;
        for i in 1..m {
            let prev = u32::from(coded[i - 1]);
            let cur = u32::from(coded[i]);
            let delta = cur - prev - step;
            if bits == 0 {
                if delta != 0 {
                    continue 'search;
                }
            } else if delta >= (1u32 << bits) {
                continue 'search;
            }
            range -= cur - prev;
            bits = bits.min(ceil_log2(range));
        }
        chosen_extra = extra;
        break;
    }

    enc.encode_literal(chosen_extra, 2);
    let mut bits = 5 + chosen_extra;
    let mut range = init_range;
    for i in 1..m {
        let prev = u32::from(coded[i - 1]);
        let cur = u32::from(coded[i]);
        let delta = cur - prev - step;
        if bits > 0 {
            enc.encode_literal(delta, bits);
        }
        range -= cur - prev;
        bits = bits.min(ceil_log2(range));
    }
}

/// Encode V palette colors using delta coding or 8-bit literals, whichever is shorter (AV1 §5.11.46).
fn write_v_colors(enc: &mut RangeEncoder, colors: &[u8]) {
    let n = colors.len();
    debug_assert!((PALETTE_MIN_SIZE..=PALETTE_MAX_SIZE).contains(&n));

    let mut deltas = [0i32; PALETTE_MAX_SIZE];
    let mut max_abs = 0u32;
    let mut nonzero_cnt = 0usize;
    for i in 1..n {
        let mut d = i32::from(colors[i]) - i32::from(colors[i - 1]);
        if d > 128 {
            d -= 256;
        } else if d < -128 {
            d += 256;
        }
        deltas[i] = d;
        max_abs = max_abs.max(d.unsigned_abs());
        if d != 0 {
            nonzero_cnt += 1;
        }
    }

    let delta_extra = if max_abs < 16 {
        Some(0u32) // 4 bits
    } else if max_abs < 32 {
        Some(1u32) // 5 bits
    } else if max_abs < 64 {
        Some(2u32) // 6 bits
    } else if max_abs < 128 {
        Some(3u32) // 7 bits
    } else {
        None
    };

    let literal_bits = 1 + 8 * n;
    if let Some(extra) = delta_extra {
        let bits = 4 + extra;
        let delta_bits = 1 + 2 + 8 + (n - 1) * (bits as usize) + nonzero_cnt;
        if delta_bits < literal_bits {
            enc.encode_bit(true);
            enc.encode_literal(extra, 2);
            enc.encode_literal(u32::from(colors[0]), 8);
            for &d in &deltas[1..n] {
                enc.encode_literal(d.unsigned_abs(), bits);
                if d != 0 {
                    enc.encode_bit(d < 0);
                }
            }
            return;
        }
    }

    enc.encode_bit(false);
    for &c in colors {
        enc.encode_literal(u32::from(c), 8);
    }
}

/// Encode `val` in `0..n` using AV1 §4.10.10 non-symmetric binary code (`NS(n)`).
fn write_uniform(enc: &mut RangeEncoder, val: usize, n: usize) {
    debug_assert!(n >= 2 && val < n);
    let bits = usize::BITS - n.leading_zeros();
    let short_values = (1usize << bits) - n;
    if val < short_values {
        enc.encode_literal(val as u32, bits - 1);
    } else {
        let shifted = val + short_values;
        enc.encode_literal((shifted >> 1) as u32, bits - 1);
        enc.encode_bit((shifted & 1) != 0);
    }
}

/// Encode one square `size x size` palette index map in AV1 §5.11.49 wavefront order.
fn write_map(
    enc: &mut RangeEncoder,
    cdfs: &mut [crate::range::Cdf<8>; 5],
    map: &[u8],
    pal_size: usize,
    size: usize,
) {
    write_uniform(enc, usize::from(map[0]), pal_size);
    for diagonal in 1..(2 * size - 1) {
        let min_col = diagonal.saturating_sub(size - 1);
        let max_col = diagonal.min(size - 1);
        for col in (min_col..=max_col).rev() {
            let row = diagonal - col;
            let (ctx, order) = color_context(map, size, row, col, pal_size);
            let target = map[row * size + col];
            let sym = order[..pal_size]
                .iter()
                .position(|&c| c == target)
                .expect("palette index in range");
            enc.encode_symbol(sym, &mut cdfs[ctx], pal_size);
        }
    }
}

/// `get_palette_color_context()` (AV1 §5.11.50): returns `(context, ordered_colors)`.
fn color_context(
    map: &[u8],
    stride: usize,
    row: usize,
    col: usize,
    size: usize,
) -> (usize, [u8; PALETTE_MAX_SIZE]) {
    let neighbours = [
        (col > 0).then(|| map[row * stride + col - 1]),
        (col > 0 && row > 0).then(|| map[(row - 1) * stride + col - 1]),
        (row > 0).then(|| map[(row - 1) * stride + col]),
    ];
    let mut scores = [0u8; PALETTE_MAX_SIZE];
    for (neighbour, weight) in neighbours.iter().zip(NEIGHBOUR_WEIGHTS) {
        if let Some(index) = neighbour {
            scores[usize::from(*index)] += weight;
        }
    }
    let mut order: [u8; PALETTE_MAX_SIZE] = std::array::from_fn(|i| i as u8);
    for i in 0..NEIGHBOURS {
        let mut best = i;
        for j in i + 1..size {
            if scores[j] > scores[best] {
                best = j;
            }
        }
        scores[i..=best].rotate_right(1);
        order[i..=best].rotate_right(1);
    }
    let hash: usize = scores
        .iter()
        .zip(HASH_MULTIPLIERS)
        .map(|(&score, mult)| usize::from(score * mult))
        .sum();
    (usize::from(CONTEXT_OF_HASH[hash]), order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_context_matches_av1_spec_scores() {
        let map = [3, 3, 3, 0];
        assert_eq!(
            color_context(&map, 2, 0, 1, 4),
            (0, [3, 0, 1, 2, 4, 5, 6, 7])
        );
        assert_eq!(
            color_context(&map, 2, 1, 1, 4),
            (4, [3, 0, 1, 2, 4, 5, 6, 7])
        );
    }

    #[test]
    fn palette_cache_skips_above_at_sb_row_boundary_and_deduplicates() {
        let mut st = PaletteState::new(32);
        let p_above = Palette {
            size: 3,
            colors: [10, 50, 200, 0, 0, 0, 0, 0],
        };
        let p_left = Palette {
            size: 2,
            colors: [50, 120, 0, 0, 0, 0, 0, 0],
        };
        st.above[4][0] = p_above;
        st.left[2][0] = p_left;
        // Inside SB (mi_row = 2): merges above + left without duplicates.
        let (buf, len) = st.build_cache(4, 2, 0);
        assert_eq!(&buf[..len], &[10, 50, 120, 200]);

        // At 64-px SB row boundary (mi_row = 16): skips above, keeps left only.
        st.left[0][0] = p_left;
        let (buf, len) = st.build_cache(4, 16, 0);
        assert_eq!(&buf[..len], &[50, 120]);
        // Mode context still counts both above and left at mi_row = 16.
        assert_eq!(st.y_mode_ctx(4, 16), 2);
    }
}
