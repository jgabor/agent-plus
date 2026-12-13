//! Per-tile adaptive CDF context for AV1 keyframes (AV1 §7.20, §10).

use crate::range::Cdf;
use crate::tables::{
    ANGLE_DELTA_CDF, COEFF_BASE_CDF, COEFF_BASE_EOB_CDF, COEFF_BR_CDF, DC_SIGN_CDF, EOB_EXTRA_CDF,
    EOB_PT_16_CDF, EOB_PT_64_CDF, EOB_PT_256_CDF, INTRA_EXT_TX_SET2_CDF, KF_Y_MODE_CDF,
    PARTITION_CDF, SKIP_CDF, TXB_SKIP_CDF, UV_MODE_CDF,
};

/// Map `base_q_idx` (0..=255) to the AV1 coefficient CDF set index `0..4` (§7.20).
pub(crate) const fn qindex_to_cdf_ctx(base_q_idx: u8) -> usize {
    if base_q_idx <= 20 {
        0
    } else if base_q_idx <= 60 {
        1
    } else if base_q_idx <= 120 {
        2
    } else {
        3
    }
}

/// Live adaptive CDFs for encoding a single-tile keyframe.
#[derive(Debug, Clone)]
pub(crate) struct KeyframeCdfs {
    pub(crate) partition: [Cdf<10>; 16],
    pub(crate) skip: [Cdf<2>; 3],
    pub(crate) kf_y_mode: [[Cdf<13>; 5]; 5],
    /// `[cfl_allowed][y_mode]` (`cfl_allowed = 0` uses 13 symbols, `1` uses 14).
    pub(crate) uv_mode: [[Cdf<14>; 13]; 2],
    pub(crate) angle_delta: [Cdf<7>; 8],
    /// `INTRA_EXT_TX_CDF[2]` (`TxSet::Dtt4Idtx`, `reduced_tx_set = 1`) for 4x4, 8x8, 16x16.
    pub(crate) intra_ext_tx: [[Cdf<5>; 13]; 3],
    pub(crate) txb_skip: [[Cdf<2>; 13]; 3],
    pub(crate) eob_pt_16: [Cdf<5>; 2],
    pub(crate) eob_pt_64: [Cdf<7>; 2],
    pub(crate) eob_pt_256: [Cdf<9>; 2],
    pub(crate) eob_extra: [[[Cdf<2>; 9]; 2]; 3],
    pub(crate) coeff_base_eob: [[[Cdf<3>; 4]; 2]; 3],
    pub(crate) coeff_base: [[[Cdf<4>; 42]; 2]; 3],
    pub(crate) coeff_br: [[[Cdf<4>; 21]; 2]; 3],
    pub(crate) dc_sign: [[Cdf<2>; 3]; 2],
}

impl KeyframeCdfs {
    /// Initialize all CDFs from AV1 §10 normative defaults for `base_q_idx`.
    pub(crate) fn new(base_q_idx: u8) -> Box<Self> {
        let q = qindex_to_cdf_ctx(base_q_idx);
        Box::new(Self {
            partition: std::array::from_fn(|i| Cdf::new(PARTITION_CDF[i])),
            skip: std::array::from_fn(|i| Cdf::new(SKIP_CDF[i])),
            kf_y_mode: std::array::from_fn(|a| {
                std::array::from_fn(|l| Cdf::new(KF_Y_MODE_CDF[a][l]))
            }),
            uv_mode: std::array::from_fn(|cfl| {
                std::array::from_fn(|m| Cdf::new(UV_MODE_CDF[cfl][m]))
            }),
            angle_delta: std::array::from_fn(|i| Cdf::new(ANGLE_DELTA_CDF[i])),
            intra_ext_tx: std::array::from_fn(|sz| {
                std::array::from_fn(|m| Cdf::new(INTRA_EXT_TX_SET2_CDF[sz][m]))
            }),
            txb_skip: std::array::from_fn(|sz| {
                std::array::from_fn(|c| Cdf::new(TXB_SKIP_CDF[q][sz][c]))
            }),
            eob_pt_16: std::array::from_fn(|p| Cdf::new(EOB_PT_16_CDF[q][p])),
            eob_pt_64: std::array::from_fn(|p| Cdf::new(EOB_PT_64_CDF[q][p])),
            eob_pt_256: std::array::from_fn(|p| Cdf::new(EOB_PT_256_CDF[q][p])),
            eob_extra: std::array::from_fn(|sz| {
                std::array::from_fn(|p| {
                    std::array::from_fn(|c| Cdf::new(EOB_EXTRA_CDF[q][sz][p][c]))
                })
            }),
            coeff_base_eob: std::array::from_fn(|sz| {
                std::array::from_fn(|p| {
                    std::array::from_fn(|c| Cdf::new(COEFF_BASE_EOB_CDF[q][sz][p][c]))
                })
            }),
            coeff_base: std::array::from_fn(|sz| {
                std::array::from_fn(|p| {
                    std::array::from_fn(|c| Cdf::new(COEFF_BASE_CDF[q][sz][p][c]))
                })
            }),
            coeff_br: std::array::from_fn(|sz| {
                std::array::from_fn(|p| {
                    std::array::from_fn(|c| Cdf::new(COEFF_BR_CDF[q][sz][p][c]))
                })
            }),
            dc_sign: std::array::from_fn(|p| {
                std::array::from_fn(|c| Cdf::new(DC_SIGN_CDF[q][p][c]))
            }),
        })
    }
}
