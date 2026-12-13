//! AV1 §5.11.39 transform coefficient coding (`coeffs()`) and §8.3.2 context
//! derivation for 2D `DCT_DCT` (and lossless 4x4 WHT) transforms.

use crate::cdf::FrameCdfs;
use crate::range::RangeEncoder;
use crate::tables::{
    DEFAULT_SCAN_4X4, DEFAULT_SCAN_8X8, DEFAULT_SCAN_16X16, NZ_MAP_CTX_OFFSET_4X4,
    NZ_MAP_CTX_OFFSET_8X8, NZ_MAP_CTX_OFFSET_16X16,
};
use crate::transform::TxSize;

/// `NUM_BASE_LEVELS` (AV1 §5.11.39).
const NUM_BASE_LEVELS: u32 = 2;
/// `COEFF_BASE_RANGE` (AV1 §5.11.39).
const COEFF_BASE_RANGE: u32 = 12;
/// Threshold at which Golomb remainder coding begins (`2 + 12 + 1 = 15`).
const MAX_BASE_BR: u32 = NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1;
/// Symbol index of `DCT_DCT` inside `TxSet::Dtt4Idtx` (`[IDTX, DCT_DCT, ADST_ADST, ADST_DCT, DCT_ADST]`).
const DCT_DCT_SYM_IN_DTT4_IDTX: usize = 1;

const CUL_LEVEL_MASK: u8 = 7;
const DC_SIGN_SHIFT: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaneType {
    Luma = 0,
    Chroma = 1,
}

fn scan_table(tx: TxSize) -> &'static [u16] {
    match tx {
        TxSize::Tx4x4 => &DEFAULT_SCAN_4X4,
        TxSize::Tx8x8 => &DEFAULT_SCAN_8X8,
        TxSize::Tx16x16 => &DEFAULT_SCAN_16X16,
    }
}

fn nz_map_ctx_offset(tx: TxSize) -> &'static [u8] {
    match tx {
        TxSize::Tx4x4 => &NZ_MAP_CTX_OFFSET_4X4,
        TxSize::Tx8x8 => &NZ_MAP_CTX_OFFSET_8X8,
        TxSize::Tx16x16 => &NZ_MAP_CTX_OFFSET_16X16,
    }
}

/// Find end-of-block (1 + scan index of last non-zero coefficient, or 0 if all zero).
pub(crate) fn find_eob(tx: TxSize, qcoeffs: &[i32]) -> usize {
    let scan = scan_table(tx);
    for (i, &pos) in scan.iter().enumerate().rev() {
        if qcoeffs[usize::from(pos)] != 0 {
            return i + 1;
        }
    }
    0
}

fn txb_skip_ctx(plane: PlaneType, tx_fills_block: bool, above: &[u8], left: &[u8]) -> usize {
    match plane {
        PlaneType::Luma if tx_fills_block => 0,
        PlaneType::Luma => {
            let top = (above.iter().fold(0u8, |a, &v| a | v) & CUL_LEVEL_MASK).min(4);
            let lft = (left.iter().fold(0u8, |a, &v| a | v) & CUL_LEVEL_MASK).min(4);
            let (max, min) = (top.max(lft), top.min(lft));
            if max == 0 {
                1
            } else if min == 0 {
                2 + usize::from(max > 3)
            } else if max <= 3 {
                4
            } else if min <= 3 {
                5
            } else {
                6
            }
        }
        PlaneType::Chroma => {
            let any = |s: &[u8]| usize::from(s.iter().any(|&v| v != 0));
            let offset = if tx_fills_block { 7 } else { 10 };
            any(above) + any(left) + offset
        }
    }
}

fn dc_sign_ctx(above: &[u8], left: &[u8]) -> usize {
    let sign_sum: i32 = above
        .iter()
        .chain(left)
        .map(|&v| {
            let neg = i32::from((v >> DC_SIGN_SHIFT) & 1);
            let pos = i32::from((v >> (DC_SIGN_SHIFT + 1)) & 1);
            pos - neg
        })
        .sum();
    match sign_sum.signum() {
        -1 => 1,
        1 => 2,
        _ => 0,
    }
}

/// Encode `val >= 0` as an AV1 §5.11.40 Golomb code (`read_golomb`).
fn write_golomb(enc: &mut RangeEncoder, val: u32) {
    let x = val + 1;
    let length = x.ilog2();
    for _ in 0..length {
        enc.encode_bit(false);
    }
    enc.encode_bit(true);
    for shift in (0..length).rev() {
        enc.encode_bit(((x >> shift) & 1) != 0);
    }
}

/// Encode one transform block's quantized coefficients (`qcoeffs`, column-major
/// `qcoeffs[c * n + r]`) and return the entropy context byte to store for
/// neighboring transform blocks.
#[allow(
    clippy::too_many_arguments,
    reason = "AV1 transform block encoding parameters"
)]
pub(crate) fn write_txb(
    enc: &mut RangeEncoder,
    cdfs: &mut FrameCdfs,
    tx: TxSize,
    plane: PlaneType,
    is_inter: bool,
    y_mode: usize,
    lossless: bool,
    tx_fills_block: bool,
    above_ctx: &[u8],
    left_ctx: &[u8],
    qcoeffs: &[i32],
    eob: usize,
) -> u8 {
    let sz_ctx = tx.ctx();
    let p = plane as usize;
    let skip_ctx = txb_skip_ctx(plane, tx_fills_block, above_ctx, left_ctx);

    if eob == 0 {
        enc.encode_bool(true, &mut cdfs.txb_skip[sz_ctx][skip_ctx]);
        return 0;
    }
    enc.encode_bool(false, &mut cdfs.txb_skip[sz_ctx][skip_ctx]);

    // Luma non-lossless blocks code `tx_type`:
    // - Inter (`reduced_tx_set = 1`): `TxSet::DctIdtx` (0 = IDTX, 1 = DCT_DCT).
    // - Intra (`reduced_tx_set = 1`): `TxSet::Dtt4Idtx` (1 = DCT_DCT).
    if plane == PlaneType::Luma && !lossless {
        if is_inter {
            enc.encode_bool(true, &mut cdfs.inter_ext_tx[sz_ctx]);
        } else {
            enc.encode_symbol(
                DCT_DCT_SYM_IN_DTT4_IDTX,
                &mut cdfs.intra_ext_tx[sz_ctx][y_mode],
                5,
            );
        }
    }

    // Encode `eob_pt` and `eob_extra`.
    let eob_pt = if eob <= 2 {
        eob
    } else {
        (eob - 1).ilog2() as usize + 2
    };
    let eob_sym = eob_pt - 1;
    match tx {
        TxSize::Tx4x4 => enc.encode_symbol(eob_sym, &mut cdfs.eob_pt_16[p], 5),
        TxSize::Tx8x8 => enc.encode_symbol(eob_sym, &mut cdfs.eob_pt_64[p], 7),
        TxSize::Tx16x16 => enc.encode_symbol(eob_sym, &mut cdfs.eob_pt_256[p], 9),
    }
    if eob_pt >= 3 {
        let extra = eob - (1 << (eob_pt - 2)) - 1;
        let eb_bits = eob_pt - 2;
        let top_bit = ((extra >> (eb_bits - 1)) & 1) != 0;
        enc.encode_bool(top_bit, &mut cdfs.eob_extra[sz_ctx][p][eob_pt - 3]);
        for shift in (0..eb_bits - 1).rev() {
            enc.encode_bit(((extra >> shift) & 1) != 0);
        }
    }

    let scan = scan_table(tx);
    let offsets = nz_map_ctx_offset(tx);
    let n = tx.side();
    let area = tx.area();

    // Level map storing `token = abs_level.min(MAX_BASE_BR)` at `[col * n + row]`.
    let mut levels = [0u8; 256];

    // Reverse scan pass: `coeff_base_eob`, `coeff_base`, and `coeff_br`.
    let last = eob - 1;
    for i in (0..=last).rev() {
        let pos = usize::from(scan[i]);
        let col = pos / n;
        let row = pos % n;
        let abs_level = qcoeffs[pos].unsigned_abs();

        // Gather neighbors for 2D class (`DCT_DCT`).
        let get = |r: usize, c: usize, lv: &[u8; 256]| -> u32 {
            if r < n && c < n {
                u32::from(lv[c * n + r])
            } else {
                0
            }
        };

        if i == last {
            let eob_ctx = if last == 0 {
                0
            } else if last <= area / 8 {
                1
            } else if last <= area / 4 {
                2
            } else {
                3
            };
            debug_assert!(abs_level >= 1);
            let sym = (abs_level - 1).min(2) as usize;
            enc.encode_symbol(sym, &mut cdfs.coeff_base_eob[sz_ctx][p][eob_ctx], 3);
        } else {
            let base_ctx = if pos == 0 {
                0
            } else {
                let mag_base = get(row + 1, col, &levels).min(3)
                    + get(row, col + 1, &levels).min(3)
                    + get(row + 1, col + 1, &levels).min(3)
                    + get(row + 2, col, &levels).min(3)
                    + get(row, col + 2, &levels).min(3);
                usize::from(offsets[pos]) + ((mag_base + 1) >> 1).min(4) as usize
            };
            let sym = abs_level.min(3) as usize;
            enc.encode_symbol(sym, &mut cdfs.coeff_base[sz_ctx][p][base_ctx], 4);
        }

        if abs_level > NUM_BASE_LEVELS {
            let group = if row == 0 && col == 0 {
                0
            } else if row < 2 && col < 2 {
                7
            } else {
                14
            };
            let mag_br = get(row + 1, col, &levels)
                + get(row, col + 1, &levels)
                + get(row + 1, col + 1, &levels);
            let br_ctx = group + ((mag_br + 1) >> 1).min(6) as usize;
            let mut rem = abs_level - (NUM_BASE_LEVELS + 1);
            for _ in 0..4 {
                let sym = rem.min(3) as usize;
                enc.encode_symbol(sym, &mut cdfs.coeff_br[sz_ctx][p][br_ctx], 4);
                if sym < 3 {
                    break;
                }
                rem -= 3;
            }
        }

        levels[pos] = abs_level.min(MAX_BASE_BR) as u8;
    }

    // Forward scan pass: signs and Golomb remainders.
    let mut level_sum: u32 = 0;
    for (i, &scan_pos) in scan.iter().enumerate().take(eob) {
        let pos = usize::from(scan_pos);
        let q = qcoeffs[pos];
        if q == 0 {
            continue;
        }
        let sign = q < 0;
        let abs_level = q.unsigned_abs();
        level_sum = level_sum.saturating_add(abs_level);

        if i == 0 {
            let ctx = dc_sign_ctx(above_ctx, left_ctx);
            enc.encode_bool(sign, &mut cdfs.dc_sign[p][ctx]);
        } else {
            enc.encode_bit(sign);
        }

        if abs_level >= MAX_BASE_BR {
            write_golomb(enc, abs_level - MAX_BASE_BR);
        }
    }

    let cul = level_sum.min(u32::from(CUL_LEVEL_MASK)) as u8;
    let dc_cat: u8 = match qcoeffs[0].signum() {
        -1 => 1,
        1 => 2,
        _ => 0,
    };
    cul | (dc_cat << DC_SIGN_SHIFT)
}
