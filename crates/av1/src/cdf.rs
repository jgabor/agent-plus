//! Per-tile adaptive CDF context for AV1 keyframes, inter frames, and
//! screen-content palette mode (AV1 §7.20, §10).

use crate::range::Cdf;
use crate::tables::{
    ANGLE_DELTA_CDF, COEFF_BASE_CDF, COEFF_BASE_EOB_CDF, COEFF_BR_CDF, DC_SIGN_CDF, DRL_CDF,
    EOB_EXTRA_CDF, EOB_PT_16_CDF, EOB_PT_64_CDF, EOB_PT_256_CDF, INTER_EXT_TX_SET3_CDF,
    INTRA_EXT_TX_SET2_CDF, INTRA_INTER_CDF, KF_Y_MODE_CDF, MV_BITS_CDF, MV_CLASS_CDF,
    MV_CLASS0_BIT_CDF, MV_JOINT_CDF, MV_SIGN_CDF, NEWMV_CDF, PALETTE_UV_COLOR_INDEX_CDF,
    PALETTE_UV_MODE_CDF, PALETTE_UV_SIZE_CDF, PALETTE_Y_COLOR_INDEX_CDF, PALETTE_Y_MODE_CDF,
    PALETTE_Y_SIZE_CDF, PARTITION_CDF, REFMV_CDF, SINGLE_REF_CDF, SKIP_CDF, TXB_SKIP_CDF,
    UV_MODE_CDF, Y_MODE_CDF, ZEROMV_CDF,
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

trait ResetCounters {
    fn reset_counters(&mut self);
}

impl<const N: usize> ResetCounters for Cdf<N> {
    fn reset_counters(&mut self) {
        self.reset_counter();
    }
}

impl<T: ResetCounters, const N: usize> ResetCounters for [T; N] {
    fn reset_counters(&mut self) {
        for elem in self {
            elem.reset_counters();
        }
    }
}

/// Live adaptive CDFs for encoding a single-tile AV1 keyframe or inter frame.
#[derive(Debug, Clone)]
pub(crate) struct FrameCdfs {
    pub(crate) partition: [Cdf<10>; 16],
    pub(crate) skip: [Cdf<2>; 3],
    pub(crate) kf_y_mode: [[Cdf<13>; 5]; 5],
    /// Inter-frame intra `y_mode`, indexed by `Size_Group` (`0..4`).
    pub(crate) y_mode: [Cdf<13>; 4],
    /// `[cfl_allowed][y_mode]` (`cfl_allowed = 0` uses 13 symbols, `1` uses 14).
    pub(crate) uv_mode: [[Cdf<14>; 13]; 2],
    pub(crate) angle_delta: [Cdf<7>; 8],
    pub(crate) intra_inter: [Cdf<2>; 4],
    pub(crate) single_ref: [[Cdf<2>; 6]; 3],
    pub(crate) new_mv: [Cdf<2>; 6],
    pub(crate) zero_mv: [Cdf<2>; 2],
    pub(crate) ref_mv: [Cdf<2>; 6],
    pub(crate) drl: [Cdf<2>; 3],
    pub(crate) mv_joint: Cdf<4>,
    pub(crate) mv_sign: [Cdf<2>; 2],
    pub(crate) mv_class: [Cdf<11>; 2],
    pub(crate) mv_class0_bit: [Cdf<2>; 2],
    pub(crate) mv_bits: [[Cdf<2>; 10]; 2],
    pub(crate) palette_y_mode: [[Cdf<2>; 3]; 7],
    pub(crate) palette_uv_mode: [Cdf<2>; 2],
    pub(crate) palette_y_size: [Cdf<7>; 7],
    pub(crate) palette_uv_size: [Cdf<7>; 7],
    pub(crate) palette_y_color_index: [[Cdf<8>; 5]; 7],
    pub(crate) palette_uv_color_index: [[Cdf<8>; 5]; 7],
    /// `INTRA_EXT_TX_CDF[2]` (`TxSet::Dtt4Idtx`, `reduced_tx_set = 1`) for 4x4, 8x8, 16x16.
    pub(crate) intra_ext_tx: [[Cdf<5>; 13]; 3],
    /// `INTER_EXT_TX_CDF[3]` (`TxSet::DctIdtx`, `reduced_tx_set = 1`) for 4x4, 8x8, 16x16.
    pub(crate) inter_ext_tx: [Cdf<2>; 3],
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

impl FrameCdfs {
    /// Initialize all CDFs from AV1 §10 normative defaults for `base_q_idx`.
    pub(crate) fn new(base_q_idx: u8) -> Box<Self> {
        let q = qindex_to_cdf_ctx(base_q_idx);
        Box::new(Self {
            partition: std::array::from_fn(|i| Cdf::new(PARTITION_CDF[i])),
            skip: std::array::from_fn(|i| Cdf::new(SKIP_CDF[i])),
            kf_y_mode: std::array::from_fn(|a| {
                std::array::from_fn(|l| Cdf::new(KF_Y_MODE_CDF[a][l]))
            }),
            y_mode: std::array::from_fn(|g| Cdf::new(Y_MODE_CDF[g])),
            uv_mode: std::array::from_fn(|cfl| {
                std::array::from_fn(|m| Cdf::new(UV_MODE_CDF[cfl][m]))
            }),
            angle_delta: std::array::from_fn(|i| Cdf::new(ANGLE_DELTA_CDF[i])),
            intra_inter: std::array::from_fn(|i| Cdf::new(INTRA_INTER_CDF[i])),
            single_ref: std::array::from_fn(|c| {
                std::array::from_fn(|p| Cdf::new(SINGLE_REF_CDF[c][p]))
            }),
            new_mv: std::array::from_fn(|i| Cdf::new(NEWMV_CDF[i])),
            zero_mv: std::array::from_fn(|i| Cdf::new(ZEROMV_CDF[i])),
            ref_mv: std::array::from_fn(|i| Cdf::new(REFMV_CDF[i])),
            drl: std::array::from_fn(|i| Cdf::new(DRL_CDF[i])),
            mv_joint: Cdf::new(MV_JOINT_CDF),
            mv_sign: std::array::from_fn(|_| Cdf::new(MV_SIGN_CDF)),
            mv_class: std::array::from_fn(|_| Cdf::new(MV_CLASS_CDF)),
            mv_class0_bit: std::array::from_fn(|_| Cdf::new(MV_CLASS0_BIT_CDF)),
            mv_bits: std::array::from_fn(|_| std::array::from_fn(|b| Cdf::new(MV_BITS_CDF[b]))),
            palette_y_mode: std::array::from_fn(|s| {
                std::array::from_fn(|c| Cdf::new(PALETTE_Y_MODE_CDF[s][c]))
            }),
            palette_uv_mode: std::array::from_fn(|c| Cdf::new(PALETTE_UV_MODE_CDF[c])),
            palette_y_size: std::array::from_fn(|s| Cdf::new(PALETTE_Y_SIZE_CDF[s])),
            palette_uv_size: std::array::from_fn(|s| Cdf::new(PALETTE_UV_SIZE_CDF[s])),
            palette_y_color_index: std::array::from_fn(|s| {
                std::array::from_fn(|c| Cdf::new(PALETTE_Y_COLOR_INDEX_CDF[s][c]))
            }),
            palette_uv_color_index: std::array::from_fn(|s| {
                std::array::from_fn(|c| Cdf::new(PALETTE_UV_COLOR_INDEX_CDF[s][c]))
            }),
            intra_ext_tx: std::array::from_fn(|sz| {
                std::array::from_fn(|m| Cdf::new(INTRA_EXT_TX_SET2_CDF[sz][m]))
            }),
            inter_ext_tx: std::array::from_fn(|sz| Cdf::new(INTER_EXT_TX_SET3_CDF[sz])),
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

    /// Reset all adaptation counters to 0 for frame-end CDF inheritance (`save_cdfs`, AV1 §7.20).
    pub(crate) fn reset_counters(&mut self) {
        self.partition.reset_counters();
        self.skip.reset_counters();
        self.kf_y_mode.reset_counters();
        self.y_mode.reset_counters();
        self.uv_mode.reset_counters();
        self.angle_delta.reset_counters();
        self.intra_inter.reset_counters();
        self.single_ref.reset_counters();
        self.new_mv.reset_counters();
        self.zero_mv.reset_counters();
        self.ref_mv.reset_counters();
        self.drl.reset_counters();
        self.mv_joint.reset_counters();
        self.mv_sign.reset_counters();
        self.mv_class.reset_counters();
        self.mv_class0_bit.reset_counters();
        self.mv_bits.reset_counters();
        self.palette_y_mode.reset_counters();
        self.palette_uv_mode.reset_counters();
        self.palette_y_size.reset_counters();
        self.palette_uv_size.reset_counters();
        self.palette_y_color_index.reset_counters();
        self.palette_uv_color_index.reset_counters();
        self.intra_ext_tx.reset_counters();
        self.inter_ext_tx.reset_counters();
        self.txb_skip.reset_counters();
        self.eob_pt_16.reset_counters();
        self.eob_pt_64.reset_counters();
        self.eob_pt_256.reset_counters();
        self.eob_extra.reset_counters();
        self.coeff_base_eob.reset_counters();
        self.coeff_base.reset_counters();
        self.coeff_br.reset_counters();
        self.dc_sign.reset_counters();
    }
}
