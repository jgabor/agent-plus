//! Forward DCT and AV1 §7.13 bit-exact inverse DCT (4x4, 8x8, 16x16) plus
//! 4x4 reversible Walsh-Hadamard transform (lossless `base_q_idx = 0`).
//!
//! Transform coefficients use AV1 / libaom column-major layout:
//! `(row r, col c)` of an `n x n` block is stored at `c * n + r`.

/// Transform size supported for residual coding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxSize {
    Tx4x4 = 0,
    Tx8x8 = 1,
    Tx16x16 = 2,
}

impl TxSize {
    pub(crate) const fn side(self) -> usize {
        match self {
            Self::Tx4x4 => 4,
            Self::Tx8x8 => 8,
            Self::Tx16x16 => 16,
        }
    }

    pub(crate) const fn area(self) -> usize {
        let s = self.side();
        s * s
    }

    pub(crate) const fn ctx(self) -> usize {
        self as usize
    }

    pub(crate) const fn row_shift(self) -> u32 {
        match self {
            Self::Tx4x4 => 0,
            Self::Tx8x8 => 1,
            Self::Tx16x16 => 2,
        }
    }
}

/// 12-bit cosine table `round(4096 * cos(k * pi / 128))` for AV1 §7.13.2.
const COSPI_BIT: u32 = 12;
const COSPI_4: i32 = 4076;
const COSPI_8: i32 = 4017;
const COSPI_12: i32 = 3920;
const COSPI_16: i32 = 3784;
const COSPI_20: i32 = 3612;
const COSPI_24: i32 = 3406;
const COSPI_28: i32 = 3166;
const COSPI_32: i32 = 2896;
const COSPI_36: i32 = 2598;
const COSPI_40: i32 = 2276;
const COSPI_44: i32 = 1931;
const COSPI_48: i32 = 1567;
const COSPI_52: i32 = 1189;
const COSPI_56: i32 = 799;
const COSPI_60: i32 = 401;

/// AV1 §4.7 `Round2(x, n)` for `n > 0` (and identity for `n == 0`).
#[inline]
const fn round2(x: i64, n: u32) -> i32 {
    if n == 0 {
        x as i32
    } else {
        ((x + (1i64 << (n - 1))) >> n) as i32
    }
}

/// Clamp intermediate value to 16-bit signed range (`[-32768, 32767]`, AV1 §7.13.3 8-bit).
#[inline]
const fn clamp16(x: i32) -> i32 {
    if x < i16::MIN as i32 {
        i16::MIN as i32
    } else if x > i16::MAX as i32 {
        i16::MAX as i32
    } else {
        x
    }
}

/// Half butterfly: `Round2(w0 * x0 + w1 * x1, COSPI_BIT)`.
#[inline]
const fn half_btf(w0: i32, x0: i32, w1: i32, x1: i32) -> i32 {
    round2(w0 as i64 * x0 as i64 + w1 as i64 * x1 as i64, COSPI_BIT)
}

/// Normative 1D 4-point inverse DCT (AV1 §7.13.2.2).
fn idct4_1d(input: &[i32; 4]) -> [i32; 4] {
    let o0 = input[0];
    let o1 = input[2];
    let o2 = input[1];
    let o3 = input[3];

    let s0 = half_btf(COSPI_32, o0, COSPI_32, o1);
    let s1 = half_btf(COSPI_32, o0, -COSPI_32, o1);
    let s2 = half_btf(COSPI_48, o2, -COSPI_16, o3);
    let s3 = half_btf(COSPI_16, o2, COSPI_48, o3);

    [
        clamp16(s0 + s3),
        clamp16(s1 + s2),
        clamp16(s1 - s2),
        clamp16(s0 - s3),
    ]
}

/// Normative 1D 8-point inverse DCT (AV1 §7.13.2.3).
fn idct8_1d(input: &[i32; 8]) -> [i32; 8] {
    let mut o = [
        input[0], input[4], input[2], input[6], input[1], input[5], input[3], input[7],
    ];
    let mut s = [0i32; 8];

    // Stage 2
    s[0] = o[0];
    s[1] = o[1];
    s[2] = o[2];
    s[3] = o[3];
    s[4] = half_btf(COSPI_56, o[4], -COSPI_8, o[7]);
    s[5] = half_btf(COSPI_24, o[5], -COSPI_40, o[6]);
    s[6] = half_btf(COSPI_40, o[5], COSPI_24, o[6]);
    s[7] = half_btf(COSPI_8, o[4], COSPI_56, o[7]);

    // Stage 3
    o[0] = half_btf(COSPI_32, s[0], COSPI_32, s[1]);
    o[1] = half_btf(COSPI_32, s[0], -COSPI_32, s[1]);
    o[2] = half_btf(COSPI_48, s[2], -COSPI_16, s[3]);
    o[3] = half_btf(COSPI_16, s[2], COSPI_48, s[3]);
    o[4] = clamp16(s[4] + s[5]);
    o[5] = clamp16(s[4] - s[5]);
    o[6] = clamp16(s[7] - s[6]);
    o[7] = clamp16(s[6] + s[7]);

    // Stage 4
    s[0] = clamp16(o[0] + o[3]);
    s[1] = clamp16(o[1] + o[2]);
    s[2] = clamp16(o[1] - o[2]);
    s[3] = clamp16(o[0] - o[3]);
    s[4] = o[4];
    s[5] = half_btf(-COSPI_32, o[5], COSPI_32, o[6]);
    s[6] = half_btf(COSPI_32, o[5], COSPI_32, o[6]);
    s[7] = o[7];

    // Stage 5
    [
        clamp16(s[0] + s[7]),
        clamp16(s[1] + s[6]),
        clamp16(s[2] + s[5]),
        clamp16(s[3] + s[4]),
        clamp16(s[3] - s[4]),
        clamp16(s[2] - s[5]),
        clamp16(s[1] - s[6]),
        clamp16(s[0] - s[7]),
    ]
}

/// Normative 1D 16-point inverse DCT (AV1 §7.13.2.4).
fn idct16_1d(input: &[i32; 16]) -> [i32; 16] {
    let mut o = [
        input[0], input[8], input[4], input[12], input[2], input[10], input[6], input[14],
        input[1], input[9], input[5], input[13], input[3], input[11], input[7], input[15],
    ];
    let mut s = [0i32; 16];

    // Stage 2
    s[..8].copy_from_slice(&o[..8]);
    s[8] = half_btf(COSPI_60, o[8], -COSPI_4, o[15]);
    s[9] = half_btf(COSPI_28, o[9], -COSPI_36, o[14]);
    s[10] = half_btf(COSPI_44, o[10], -COSPI_20, o[13]);
    s[11] = half_btf(COSPI_12, o[11], -COSPI_52, o[12]);
    s[12] = half_btf(COSPI_52, o[11], COSPI_12, o[12]);
    s[13] = half_btf(COSPI_20, o[10], COSPI_44, o[13]);
    s[14] = half_btf(COSPI_36, o[9], COSPI_28, o[14]);
    s[15] = half_btf(COSPI_4, o[8], COSPI_60, o[15]);

    // Stage 3
    o[..4].copy_from_slice(&s[..4]);
    o[4] = half_btf(COSPI_56, s[4], -COSPI_8, s[7]);
    o[5] = half_btf(COSPI_24, s[5], -COSPI_40, s[6]);
    o[6] = half_btf(COSPI_40, s[5], COSPI_24, s[6]);
    o[7] = half_btf(COSPI_8, s[4], COSPI_56, s[7]);
    o[8] = clamp16(s[8] + s[9]);
    o[9] = clamp16(s[8] - s[9]);
    o[10] = clamp16(s[11] - s[10]);
    o[11] = clamp16(s[10] + s[11]);
    o[12] = clamp16(s[12] + s[13]);
    o[13] = clamp16(s[12] - s[13]);
    o[14] = clamp16(s[15] - s[14]);
    o[15] = clamp16(s[14] + s[15]);

    // Stage 4
    s[0] = half_btf(COSPI_32, o[0], COSPI_32, o[1]);
    s[1] = half_btf(COSPI_32, o[0], -COSPI_32, o[1]);
    s[2] = half_btf(COSPI_48, o[2], -COSPI_16, o[3]);
    s[3] = half_btf(COSPI_16, o[2], COSPI_48, o[3]);
    s[4] = clamp16(o[4] + o[5]);
    s[5] = clamp16(o[4] - o[5]);
    s[6] = clamp16(o[7] - o[6]);
    s[7] = clamp16(o[6] + o[7]);
    s[8] = o[8];
    s[9] = half_btf(-COSPI_16, o[9], COSPI_48, o[14]);
    s[10] = half_btf(-COSPI_48, o[10], -COSPI_16, o[13]);
    s[11] = o[11];
    s[12] = o[12];
    s[13] = half_btf(-COSPI_16, o[10], COSPI_48, o[13]);
    s[14] = half_btf(COSPI_48, o[9], COSPI_16, o[14]);
    s[15] = o[15];

    // Stage 5
    o[0] = clamp16(s[0] + s[3]);
    o[1] = clamp16(s[1] + s[2]);
    o[2] = clamp16(s[1] - s[2]);
    o[3] = clamp16(s[0] - s[3]);
    o[4] = s[4];
    o[5] = half_btf(-COSPI_32, s[5], COSPI_32, s[6]);
    o[6] = half_btf(COSPI_32, s[5], COSPI_32, s[6]);
    o[7] = s[7];
    o[8] = clamp16(s[8] + s[11]);
    o[9] = clamp16(s[9] + s[10]);
    o[10] = clamp16(s[9] - s[10]);
    o[11] = clamp16(s[8] - s[11]);
    o[12] = clamp16(s[15] - s[12]);
    o[13] = clamp16(s[14] - s[13]);
    o[14] = clamp16(s[13] + s[14]);
    o[15] = clamp16(s[12] + s[15]);

    // Stage 6
    s[0] = clamp16(o[0] + o[7]);
    s[1] = clamp16(o[1] + o[6]);
    s[2] = clamp16(o[2] + o[5]);
    s[3] = clamp16(o[3] + o[4]);
    s[4] = clamp16(o[3] - o[4]);
    s[5] = clamp16(o[2] - o[5]);
    s[6] = clamp16(o[1] - o[6]);
    s[7] = clamp16(o[0] - o[7]);
    s[8] = o[8];
    s[9] = o[9];
    s[10] = half_btf(-COSPI_32, o[10], COSPI_32, o[13]);
    s[11] = half_btf(-COSPI_32, o[11], COSPI_32, o[12]);
    s[12] = half_btf(COSPI_32, o[11], COSPI_32, o[12]);
    s[13] = half_btf(COSPI_32, o[10], COSPI_32, o[13]);
    s[14] = o[14];
    s[15] = o[15];

    // Stage 7
    [
        clamp16(s[0] + s[15]),
        clamp16(s[1] + s[14]),
        clamp16(s[2] + s[13]),
        clamp16(s[3] + s[12]),
        clamp16(s[4] + s[11]),
        clamp16(s[5] + s[10]),
        clamp16(s[6] + s[9]),
        clamp16(s[7] + s[8]),
        clamp16(s[7] - s[8]),
        clamp16(s[6] - s[9]),
        clamp16(s[5] - s[10]),
        clamp16(s[4] - s[11]),
        clamp16(s[3] - s[12]),
        clamp16(s[2] - s[13]),
        clamp16(s[1] - s[14]),
        clamp16(s[0] - s[15]),
    ]
}

/// Normative 2D inverse DCT (`DCT_DCT`, AV1 §7.13.3) added to `pred` and clamped to `u8`.
/// `dequant` is column-major (`dequant[c * n + r]`); `dst` is row-major with `dst_stride`.
pub(crate) fn inverse_dct_add(
    tx: TxSize,
    dequant: &[i32],
    pred: &[u8],
    dst: &mut [u8],
    dst_stride: usize,
) {
    let n = tx.side();
    let row_shift = tx.row_shift();
    let mut tmp = [0i32; 256];

    // Row pass: transform each row `r` across columns `0..n`, then round2(_, row_shift).
    match tx {
        TxSize::Tx4x4 => {
            for r in 0..4 {
                let row = [
                    clamp16(dequant[r]),
                    clamp16(dequant[4 + r]),
                    clamp16(dequant[8 + r]),
                    clamp16(dequant[12 + r]),
                ];
                let out = idct4_1d(&row);
                for c in 0..4 {
                    tmp[r * 4 + c] = clamp16(round2(i64::from(out[c]), row_shift));
                }
            }
            for c in 0..4 {
                let col = [tmp[c], tmp[4 + c], tmp[8 + c], tmp[12 + c]];
                let out = idct4_1d(&col);
                for r in 0..4 {
                    let delta = round2(i64::from(out[r]), 4);
                    let p = i32::from(pred[r * 4 + c]);
                    dst[r * dst_stride + c] = (p + delta).clamp(0, 255) as u8;
                }
            }
        }
        TxSize::Tx8x8 => {
            for r in 0..8 {
                let mut row = [0i32; 8];
                for c in 0..8 {
                    row[c] = clamp16(dequant[c * 8 + r]);
                }
                let out = idct8_1d(&row);
                for c in 0..8 {
                    tmp[r * 8 + c] = clamp16(round2(i64::from(out[c]), row_shift));
                }
            }
            for c in 0..8 {
                let mut col = [0i32; 8];
                for r in 0..8 {
                    col[r] = tmp[r * 8 + c];
                }
                let out = idct8_1d(&col);
                for r in 0..8 {
                    let delta = round2(i64::from(out[r]), 4);
                    let p = i32::from(pred[r * 8 + c]);
                    dst[r * dst_stride + c] = (p + delta).clamp(0, 255) as u8;
                }
            }
        }
        TxSize::Tx16x16 => {
            for r in 0..16 {
                let mut row = [0i32; 16];
                for c in 0..16 {
                    row[c] = clamp16(dequant[c * 16 + r]);
                }
                let out = idct16_1d(&row);
                for c in 0..16 {
                    tmp[r * 16 + c] = clamp16(round2(i64::from(out[c]), row_shift));
                }
            }
            for c in 0..16 {
                let mut col = [0i32; 16];
                for r in 0..16 {
                    col[r] = tmp[r * 16 + c];
                }
                let out = idct16_1d(&col);
                for r in 0..16 {
                    let delta = round2(i64::from(out[r]), 4);
                    let p = i32::from(pred[r * 16 + c]);
                    dst[r * dst_stride + c] = (p + delta).clamp(0, 255) as u8;
                }
            }
        }
    }
    let _ = n;
}

/// 1D forward DCT4 (transpose of `idct4_1d`, scaled by `sqrt(2)` per pass).
fn fdct4_1d(input: &[i32; 4]) -> [i32; 4] {
    let s0 = input[0] + input[3];
    let s1 = input[1] + input[2];
    let s2 = input[1] - input[2];
    let s3 = input[0] - input[3];

    let o0 = half_btf(COSPI_32, s0, COSPI_32, s1);
    let o1 = half_btf(COSPI_32, s0, -COSPI_32, s1);
    let o2 = half_btf(COSPI_48, s2, COSPI_16, s3);
    let o3 = half_btf(-COSPI_16, s2, COSPI_48, s3);

    [o0, o2, o1, o3]
}

/// 1D forward DCT8 (exact transpose of `idct8_1d`).
fn fdct8_1d(input: &[i32; 8]) -> [i32; 8] {
    let s = [
        input[0] + input[7],
        input[1] + input[6],
        input[2] + input[5],
        input[3] + input[4],
        input[3] - input[4],
        input[2] - input[5],
        input[1] - input[6],
        input[0] - input[7],
    ];

    let o0 = s[0] + s[3];
    let o1 = s[1] + s[2];
    let o2 = s[1] - s[2];
    let o3 = s[0] - s[3];
    let o4 = s[4];
    let o5 = half_btf(-COSPI_32, s[5], COSPI_32, s[6]);
    let o6 = half_btf(COSPI_32, s[5], COSPI_32, s[6]);
    let o7 = s[7];

    let t0 = half_btf(COSPI_32, o0, COSPI_32, o1);
    let t1 = half_btf(COSPI_32, o0, -COSPI_32, o1);
    let t2 = half_btf(COSPI_48, o2, COSPI_16, o3);
    let t3 = half_btf(-COSPI_16, o2, COSPI_48, o3);
    let t4 = o4 + o5;
    let t5 = o4 - o5;
    let t6 = o7 - o6;
    let t7 = o6 + o7;

    let r4 = half_btf(COSPI_56, t4, COSPI_8, t7);
    let r7 = half_btf(-COSPI_8, t4, COSPI_56, t7);
    let r5 = half_btf(COSPI_24, t5, COSPI_40, t6);
    let r6 = half_btf(-COSPI_40, t5, COSPI_24, t6);

    [t0, r4, t2, r6, t1, r5, t3, r7]
}

/// 1D forward DCT16 (exact transpose of `idct16_1d`).
fn fdct16_1d(input: &[i32; 16]) -> [i32; 16] {
    let mut s = [0i32; 16];
    // Transpose of stage 7:
    for i in 0..8 {
        s[i] = input[i] + input[15 - i];
        s[15 - i] = input[i] - input[15 - i];
    }

    // Transpose of stage 6:
    let mut o = [0i32; 16];
    o[0] = s[0] + s[7];
    o[1] = s[1] + s[6];
    o[2] = s[2] + s[5];
    o[3] = s[3] + s[4];
    o[4] = s[3] - s[4];
    o[5] = s[2] - s[5];
    o[6] = s[1] - s[6];
    o[7] = s[0] - s[7];
    o[8] = s[8];
    o[9] = s[9];
    o[10] = half_btf(-COSPI_32, s[10], COSPI_32, s[13]);
    o[11] = half_btf(-COSPI_32, s[11], COSPI_32, s[12]);
    o[12] = half_btf(COSPI_32, s[11], COSPI_32, s[12]);
    o[13] = half_btf(COSPI_32, s[10], COSPI_32, s[13]);
    o[14] = s[14];
    o[15] = s[15];

    // Transpose of stage 5:
    s[0] = o[0] + o[3];
    s[1] = o[1] + o[2];
    s[2] = o[1] - o[2];
    s[3] = o[0] - o[3];
    s[4] = o[4];
    s[5] = half_btf(-COSPI_32, o[5], COSPI_32, o[6]);
    s[6] = half_btf(COSPI_32, o[5], COSPI_32, o[6]);
    s[7] = o[7];
    s[8] = o[8] + o[11];
    s[9] = o[9] + o[10];
    s[10] = o[9] - o[10];
    s[11] = o[8] - o[11];
    s[12] = o[15] - o[12];
    s[13] = o[14] - o[13];
    s[14] = o[13] + o[14];
    s[15] = o[12] + o[15];

    // Transpose of stage 4:
    o[0] = half_btf(COSPI_32, s[0], COSPI_32, s[1]);
    o[1] = half_btf(COSPI_32, s[0], -COSPI_32, s[1]);
    o[2] = half_btf(COSPI_48, s[2], COSPI_16, s[3]);
    o[3] = half_btf(-COSPI_16, s[2], COSPI_48, s[3]);
    o[4] = s[4] + s[5];
    o[5] = s[4] - s[5];
    o[6] = s[7] - s[6];
    o[7] = s[6] + s[7];
    o[8] = s[8];
    o[9] = half_btf(-COSPI_16, s[9], COSPI_48, s[14]);
    o[10] = half_btf(-COSPI_48, s[10], -COSPI_16, s[13]);
    o[11] = s[11];
    o[12] = s[12];
    o[13] = half_btf(-COSPI_16, s[10], COSPI_48, s[13]);
    o[14] = half_btf(COSPI_48, s[9], COSPI_16, s[14]);
    o[15] = s[15];

    // Transpose of stage 3:
    s[0] = o[0];
    s[1] = o[1];
    s[2] = o[2];
    s[3] = o[3];
    s[4] = half_btf(COSPI_56, o[4], COSPI_8, o[7]);
    s[5] = half_btf(COSPI_24, o[5], COSPI_40, o[6]);
    s[6] = half_btf(-COSPI_40, o[5], COSPI_24, o[6]);
    s[7] = half_btf(-COSPI_8, o[4], COSPI_56, o[7]);
    s[8] = o[8] + o[9];
    s[9] = o[8] - o[9];
    s[10] = o[11] - o[10];
    s[11] = o[10] + o[11];
    s[12] = o[12] + o[13];
    s[13] = o[12] - o[13];
    s[14] = o[15] - o[14];
    s[15] = o[14] + o[15];

    // Transpose of stage 2:
    o[0] = s[0];
    o[1] = s[1];
    o[2] = s[2];
    o[3] = s[3];
    o[4] = s[4];
    o[5] = s[5];
    o[6] = s[6];
    o[7] = s[7];
    o[8] = half_btf(COSPI_60, s[8], COSPI_4, s[15]);
    o[9] = half_btf(COSPI_28, s[9], COSPI_36, s[14]);
    o[10] = half_btf(COSPI_44, s[10], COSPI_20, s[13]);
    o[11] = half_btf(COSPI_12, s[11], COSPI_52, s[12]);
    o[12] = half_btf(-COSPI_52, s[11], COSPI_12, s[12]);
    o[13] = half_btf(-COSPI_20, s[10], COSPI_44, s[13]);
    o[14] = half_btf(-COSPI_36, s[9], COSPI_28, s[14]);
    o[15] = half_btf(-COSPI_4, s[8], COSPI_60, s[15]);

    // Inverse of stage 1 bit-reversal:
    [
        o[0], o[8], o[4], o[12], o[2], o[10], o[6], o[14], o[1], o[9], o[5], o[13], o[3], o[11],
        o[7], o[15],
    ]
}

/// Forward 2D DCT of row-major `residual` (`n x n`) into column-major `out` (`out[c * n + r]`),
/// scaled to match AV1's inverse DCT and quantizer tables.
pub(crate) fn forward_dct(tx: TxSize, residual: &[i16], out: &mut [i32]) {
    // Each 1D transpose butterfly has norm `sqrt(N / 2)`.
    // 2D butterfly therefore has gain `N / 2`.
    // AV1's inverse DCT + shifts divide by:
    // - 4x4: `2 * 16 = 32` -> need `2D * 16 / (N/2)` = `8`? Wait:
    //   Check constant 1:
    //   - 4x4: 1D on [1,1,1,1] gives s0=2,s1=2 -> o0 = 4*cospi32/4096 = 2*sqrt(2).
    //     2D on 4x4 of 1s gives (2*sqrt(2))^2 = 8.
    //     We need DC = 32 -> multiply by 4 (shift left 2)!
    //   - 8x8: 1D on 8 ones gives 8/sqrt(2) = 4*sqrt(2).
    //     2D on 8x8 of 1s gives 32.
    //     We need DC = 64 -> multiply by 2 (shift left 1)!
    //   - 16x16: 1D on 16 ones gives 16/sqrt(2) = 8*sqrt(2).
    //     2D on 16x16 of 1s gives 128.
    //     We need DC = 128 -> multiply by 1 (shift 0)!
    let mut tmp = [0i32; 256];
    match tx {
        TxSize::Tx4x4 => {
            for c in 0..4 {
                let col = [
                    i32::from(residual[c]) << 2,
                    i32::from(residual[4 + c]) << 2,
                    i32::from(residual[8 + c]) << 2,
                    i32::from(residual[12 + c]) << 2,
                ];
                let t = fdct4_1d(&col);
                for r in 0..4 {
                    tmp[r * 4 + c] = t[r];
                }
            }
            for r in 0..4 {
                let row = [tmp[r * 4], tmp[r * 4 + 1], tmp[r * 4 + 2], tmp[r * 4 + 3]];
                let t = fdct4_1d(&row);
                for c in 0..4 {
                    out[c * 4 + r] = t[c];
                }
            }
        }
        TxSize::Tx8x8 => {
            for c in 0..8 {
                let mut col = [0i32; 8];
                for r in 0..8 {
                    col[r] = i32::from(residual[r * 8 + c]) << 1;
                }
                let t = fdct8_1d(&col);
                for r in 0..8 {
                    tmp[r * 8 + c] = t[r];
                }
            }
            for r in 0..8 {
                let mut row = [0i32; 8];
                row.copy_from_slice(&tmp[r * 8..r * 8 + 8]);
                let t = fdct8_1d(&row);
                for c in 0..8 {
                    out[c * 8 + r] = t[c];
                }
            }
        }
        TxSize::Tx16x16 => {
            for c in 0..16 {
                let mut col = [0i32; 16];
                for r in 0..16 {
                    col[r] = i32::from(residual[r * 16 + c]);
                }
                let t = fdct16_1d(&col);
                for r in 0..16 {
                    tmp[r * 16 + c] = t[r];
                }
            }
            for r in 0..16 {
                let mut row = [0i32; 16];
                row.copy_from_slice(&tmp[r * 16..r * 16 + 16]);
                let t = fdct16_1d(&row);
                for c in 0..16 {
                    out[c * 16 + r] = t[c];
                }
            }
        }
    }
}

/// Forward 4x4 reversible Walsh-Hadamard transform (exact inverse of AV1 §7.13.2.10).
/// Input is row-major 4x4 residual; output is column-major `out[c * 4 + r]` (quantized levels,
/// since `dc_quant = ac_quant = 4` and AV1 inverse WHT shifts `dequant` right by 2).
pub(crate) fn forward_wht4x4(residual: &[i16; 16], out: &mut [i32; 16]) {
    let mut tmp = [0i32; 16];
    // Column pass: exact inverse of inverse_wht4x4_add's column pass.
    for col in 0..4 {
        let mut a = i32::from(residual[col]);
        let mut b = i32::from(residual[4 + col]);
        let mut c = i32::from(residual[8 + col]);
        let mut d = i32::from(residual[12 + col]);
        a += b;
        d -= c;
        let e = (a - d) >> 1;
        b = e - b;
        c = e - c;
        a -= c;
        d += b;
        tmp[col] = a;
        tmp[4 + col] = c;
        tmp[8 + col] = d;
        tmp[12 + col] = b;
    }
    // Row pass: exact inverse of inverse_wht4x4_add's row pass.
    for r in 0..4 {
        let mut a = tmp[r * 4];
        let mut b = tmp[r * 4 + 1];
        let mut c = tmp[r * 4 + 2];
        let mut d = tmp[r * 4 + 3];
        a += b;
        d -= c;
        let e = (a - d) >> 1;
        b = e - b;
        c = e - c;
        a -= c;
        d += b;
        out[r] = a;
        out[4 + r] = c;
        out[8 + r] = d;
        out[12 + r] = b;
    }
}

/// Normative 4x4 inverse Walsh-Hadamard transform (AV1 §7.13.2.10), added to `pred`.
pub(crate) fn inverse_wht4x4_add(
    dequant: &[i32; 16],
    pred: &[u8; 16],
    dst: &mut [u8],
    dst_stride: usize,
) {
    let mut tmp = [0i32; 16];
    // Row pass
    for r in 0..4 {
        let mut a = dequant[r] >> 2;
        let mut c = dequant[4 + r] >> 2;
        let mut d = dequant[8 + r] >> 2;
        let mut b = dequant[12 + r] >> 2;
        a += c;
        d -= b;
        let e = (a - d) >> 1;
        b = e - b;
        c = e - c;
        a -= b;
        d += c;
        tmp[r * 4] = a;
        tmp[r * 4 + 1] = b;
        tmp[r * 4 + 2] = c;
        tmp[r * 4 + 3] = d;
    }
    // Column pass
    for col in 0..4 {
        let mut a = tmp[col];
        let mut c = tmp[4 + col];
        let mut d = tmp[8 + col];
        let mut b = tmp[12 + col];
        a += c;
        d -= b;
        let e = (a - d) >> 1;
        b = e - b;
        c = e - c;
        a -= b;
        d += c;
        let vals = [a, b, c, d];
        for (r, &delta) in vals.iter().enumerate() {
            let p = i32::from(pred[r * 4 + col]);
            dst[r * dst_stride + col] = (p + delta).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dct_roundtrip_all_sizes() {
        for tx in [TxSize::Tx4x4, TxSize::Tx8x8, TxSize::Tx16x16] {
            let n = tx.side();
            let mut pred = vec![128u8; n * n];
            let mut target = vec![0u8; n * n];
            let mut res = vec![0i16; n * n];
            for r in 0..n {
                for c in 0..n {
                    let v = ((r * 13 + c * 7 + (r ^ c) * 5) % 240 + 8) as u8;
                    target[r * n + c] = v;
                    pred[r * n + c] = 128;
                    res[r * n + c] = i16::from(v) - 128;
                }
            }
            let mut coeffs = vec![0i32; n * n];
            forward_dct(tx, &res, &mut coeffs);
            let mut recon = vec![0u8; n * n];
            inverse_dct_add(tx, &coeffs, &pred, &mut recon, n);
            for i in 0..n * n {
                let diff = (i32::from(recon[i]) - i32::from(target[i])).abs();
                assert!(
                    diff <= 2,
                    "{tx:?} idx {i}: target {} recon {} (diff {diff})",
                    target[i],
                    recon[i]
                );
            }
        }
    }

    #[test]
    fn wht4x4_exact_lossless_roundtrip() {
        let mut pred = [100u8; 16];
        let mut target = [0u8; 16];
        let mut res = [0i16; 16];
        for i in 0..16 {
            pred[i] = (50 + i * 7) as u8;
            target[i] = ((i * 37 + 13) % 256) as u8;
            res[i] = i16::from(target[i]) - i16::from(pred[i]);
        }
        let mut q = [0i32; 16];
        forward_wht4x4(&res, &mut q);
        let deq: [i32; 16] = std::array::from_fn(|i| q[i] * 4);
        let mut recon = [0u8; 16];
        inverse_wht4x4_add(&deq, &pred, &mut recon, 4);
        assert_eq!(recon, target);
    }
}
