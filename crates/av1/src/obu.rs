//! AV1 OBU framing, Sequence Header OBU, and Keyframe / Inter `OBU_FRAME` writer.

use crate::bitwriter::{BitWriter, write_leb128};

pub(crate) const OBU_SEQUENCE_HEADER: u8 = 1;
pub(crate) const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_FRAME: u8 = 6;

/// Select a Main Profile level index whose MaxPicSize / MaxHSize / MaxVSize
/// accommodates `width x height` (AV1 Annex A.3).
pub(crate) fn seq_level_idx(width: u32, height: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    if width <= 2048 && height <= 1152 && pixels <= 2_359_296 {
        8 // Level 4.0
    } else if pixels <= 8_912_896 {
        12 // Level 5.0
    } else {
        16 // Level 6.0
    }
}

/// Write an OBU header + LEB128 size + payload into `out`.
pub(crate) fn write_obu(out: &mut Vec<u8>, obu_type: u8, payload: &[u8]) {
    // obu_forbidden_bit (0) | obu_type (4) | obu_extension_flag (0) | obu_has_size_field (1) | obu_reserved_1bit (0)
    let header = (obu_type << 3) | 0b0000_0010;
    out.push(header);
    write_leb128(out, payload.len());
    out.extend_from_slice(payload);
}

/// Write a Temporal Delimiter OBU (0-byte payload).
pub(crate) fn write_temporal_delimiter(out: &mut Vec<u8>) {
    write_obu(out, OBU_TEMPORAL_DELIMITER, &[]);
}

/// Build the payload bytes of an AV1 Main Profile (8-bit 4:2:0, 64x64 SB)
/// Sequence Header OBU (`sequence_header_obu()`, AV1 §5.5).
pub(crate) fn build_sequence_header_payload(width: u32, height: u32) -> Vec<u8> {
    let mut w = BitWriter::with_capacity(32);
    // seq_profile = 0 (Main Profile: 8-bit 4:2:0)
    w.write_bits(0, 3);
    // still_picture = 0, reduced_still_picture_header = 0
    w.write_bit(false);
    w.write_bit(false);
    // timing_info_present_flag = 0
    w.write_bit(false);
    // initial_display_delay_present_flag = 0
    w.write_bit(false);
    // operating_points_cnt_minus_1 = 0 (1 operating point)
    w.write_bits(0, 5);
    // operating_point_idc[0] = 0
    w.write_bits(0, 12);
    // seq_level_idx[0]
    let level = seq_level_idx(width, height);
    w.write_bits(level, 5);
    if level > 7 {
        // seq_tier[0] = 0 (Main tier)
        w.write_bit(false);
    }

    let width_bits = (32 - (width - 1).leading_zeros()).max(1) as u8;
    let height_bits = (32 - (height - 1).leading_zeros()).max(1) as u8;
    w.write_bits(u32::from(width_bits - 1), 4);
    w.write_bits(u32::from(height_bits - 1), 4);
    w.write_bits(width - 1, width_bits);
    w.write_bits(height - 1, height_bits);

    // frame_id_numbers_present_flag = 0
    w.write_bit(false);
    // use_128x128_superblock = 0 (64x64 superblocks)
    w.write_bit(false);
    // enable_filter_intra = 0
    w.write_bit(false);
    // enable_intra_edge_filter = 0
    w.write_bit(false);

    // Inter tools (!reduced_still_picture_header):
    // enable_interintra_compound = 0
    w.write_bit(false);
    // enable_masked_compound = 0
    w.write_bit(false);
    // enable_warped_motion = 0
    w.write_bit(false);
    // enable_dual_filter = 0
    w.write_bit(false);
    // enable_order_hint = 0
    w.write_bit(false);
    // seq_choose_screen_content_tools = 1 (SELECT_SCREEN_CONTENT_TOOLS = 2)
    w.write_bit(true);
    // seq_choose_integer_mv = 1 (SELECT_INTEGER_MV = 2)
    w.write_bit(true);

    // enable_superres = 0
    w.write_bit(false);
    // enable_cdef = 0
    w.write_bit(false);
    // enable_restoration = 0
    w.write_bit(false);

    // color_config():
    // high_bitdepth = 0 (8-bit)
    w.write_bit(false);
    // mono_chrome = 0 (4:2:0)
    w.write_bit(false);
    // color_description_present_flag = 1 (BT.709)
    w.write_bit(true);
    w.write_bits(1, 8); // color_primaries = CP_BT_709
    w.write_bits(1, 8); // transfer_characteristics = TC_BT_709
    w.write_bits(1, 8); // matrix_coefficients = MC_BT_709
    // color_range = 1 (full range 0..255 for crisp desktop color fidelity)
    w.write_bit(true);
    // chroma_sample_position = 0 (CSP_UNKNOWN)
    w.write_bits(0, 2);
    // separate_uv_delta_q = 0
    w.write_bit(false);

    // film_grain_params_present = 0
    w.write_bit(false);

    w.write_trailing_bits();
    w.into_bytes()
}

/// Write a complete Sequence Header OBU into `out`.
pub(crate) fn write_sequence_header(out: &mut Vec<u8>, width: u32, height: u32) {
    let payload = build_sequence_header_payload(width, height);
    write_obu(out, OBU_SEQUENCE_HEADER, &payload);
}

/// `tile_log2(blk_size, target)` from AV1 §5.9.15.
fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

/// What a frame refers to, and what refers to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameKind {
    /// A `KEY_FRAME`, which refers to nothing.
    Key,
    /// An `INTER_FRAME` that takes the pixels and the CDFs in slot 0, and
    /// puts its own there.
    Inter,
    /// An `INTER_FRAME` that takes the pixels in slot 0 and the default
    /// CDFs, and leaves every slot as it was.
    Repeat,
}

/// Frame header parameters for a single-tile `OBU_FRAME`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameHeaderParams {
    pub(crate) kind: FrameKind,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) base_q_idx: u8,
    pub(crate) disable_cdf_update: bool,
    pub(crate) allow_screen_content_tools: bool,
}

/// Write a single-tile Keyframe or Inter `OBU_FRAME`
/// (`frame_header_obu` + `byte_alignment` + tile bytes).
pub(crate) fn write_frame_obu(out: &mut Vec<u8>, params: FrameHeaderParams, tile_data: &[u8]) {
    let is_keyframe = params.kind == FrameKind::Key;
    let mut w = BitWriter::with_capacity(48 + tile_data.len());
    // show_existing_frame = 0
    w.write_bit(false);
    // frame_type: KEY_FRAME (0) or INTER_FRAME (1)
    w.write_bits(u32::from(!is_keyframe), 2);
    // show_frame = 1 (implies showable_frame = !is_keyframe)
    w.write_bit(true);
    if !is_keyframe {
        // error_resilient_mode = 0 (lets primary_ref_frame say where the CDFs come from)
        w.write_bit(false);
    }
    // disable_cdf_update
    w.write_bit(params.disable_cdf_update);
    // allow_screen_content_tools (seq_choose_screen_content_tools = 1)
    w.write_bit(params.allow_screen_content_tools);
    if params.allow_screen_content_tools {
        // force_integer_mv = 1 (coded whenever allow_screen_content_tools = 1
        // and seq_choose_integer_mv = 1, even on keyframes; AV1 §5.9.2).
        w.write_bit(true);
    }
    // frame_size_override_flag = 0 (use sequence header max_frame_width/height)
    w.write_bit(false);
    // order_hint: 0 bits (enable_order_hint = 0)
    if !is_keyframe {
        let (primary_ref_frame, refresh_frame_flags) = match params.kind {
            // PRIMARY_REF_NONE (default CDFs), and no slot updated
            FrameKind::Repeat => (7, 0x00),
            // Frame-end CDFs from ref_frame_idx[0] = slot 0, which this
            // reconstructed frame then updates
            _ => (0, 0x01),
        };
        w.write_bits(primary_ref_frame, 3);
        w.write_bits(refresh_frame_flags, 8);
        // ref_frame_idx[0..7] = all slot 0 (`LAST_FRAME`..=`ALTREF_FRAME`)
        for _ in 0..7 {
            w.write_bits(0, 3);
        }
    }
    // render_and_frame_size_different = 0
    w.write_bit(false);
    if is_keyframe {
        if params.allow_screen_content_tools {
            // allow_intrabc = 0
            w.write_bit(false);
        }
    } else {
        // allow_high_precision_mv: coded only when !force_integer_mv
        if !params.allow_screen_content_tools {
            w.write_bit(false);
        }
        // is_filter_switchable = 0, interpolation_filter = 0 (EIGHTTAP)
        w.write_bit(false);
        w.write_bits(0, 2);
        // is_motion_mode_switchable = 0
        w.write_bit(false);
        // use_ref_frame_mvs: omitted (enable_ref_frame_mvs = 0)
    }
    // disable_frame_end_update_cdf (only coded if !disable_cdf_update)
    if !params.disable_cdf_update {
        w.write_bit(false);
    }

    // tile_info() for 1x1 tile:
    let mi_cols = 2 * params.width.div_ceil(8);
    let mi_rows = 2 * params.height.div_ceil(8);
    let sb_cols = mi_cols.div_ceil(16);
    let sb_rows = mi_rows.div_ceil(16);
    // MAX_TILE_WIDTH = 4096 = 64 superblocks of 64px -> min_log2_tile_cols = 0 for width <= 4096
    let max_tile_cols_log2 = tile_log2(1, sb_cols).min(6);
    let max_tile_rows_log2 = tile_log2(1, sb_rows).min(6);
    // uniform_tile_spacing_flag = 1
    w.write_bit(true);
    // increment_tile_cols_log2 = 0 (stop at tile_cols_log2 = 0)
    if max_tile_cols_log2 > 0 {
        w.write_bit(false);
    }
    // increment_tile_rows_log2 = 0 (stop at tile_rows_log2 = 0)
    if max_tile_rows_log2 > 0 {
        w.write_bit(false);
    }

    // quantization_params():
    w.write_bits(u32::from(params.base_q_idx), 8);
    // DeltaQYDc = 0, DeltaQUDc = 0, DeltaQUAc = 0 (diff_coded = 0 each)
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);
    // using_qmatrix = 0
    w.write_bit(false);

    // segmentation_params(): segmentation_enabled = 0
    w.write_bit(false);

    // delta_q_params(): coded only if base_q_idx > 0
    if params.base_q_idx > 0 {
        // delta_q_present = 0
        w.write_bit(false);
    }

    let coded_lossless = params.base_q_idx == 0;

    // loop_filter_params(): coded only if !coded_lossless
    if !coded_lossless {
        w.write_bits(0, 6); // loop_filter_level[0] = 0
        w.write_bits(0, 6); // loop_filter_level[1] = 0
        w.write_bits(0, 3); // loop_filter_sharpness = 0
        w.write_bit(false); // loop_filter_delta_enabled = 0
    }

    // cdef_params(): omitted (enable_cdef = 0)
    // lr_params(): omitted (enable_restoration = 0)

    // tx_mode(): coded only if !coded_lossless
    if !coded_lossless {
        // tx_mode_select = 0 -> TX_MODE_LARGEST
        w.write_bit(false);
    }

    if !is_keyframe {
        // reference_select = 0 (SINGLE_REFERENCE)
        w.write_bit(false);
    }

    // skip_mode_params(): omitted (reference_select = 0, enable_order_hint = 0)
    // allow_warped_motion: omitted (enable_warped_motion = 0)

    // reduced_tx_set = 1
    w.write_bit(true);

    if !is_keyframe {
        // global_motion_params(): 7 refs (`LAST_FRAME`..=`ALTREF_FRAME`), each `is_global = 0` (IDENTITY).
        w.write_bits(0, 7);
    }

    // film_grain_params(): omitted (film_grain_params_present = 0)

    // Byte-align before tile_group_obu() inside OBU_FRAME.
    w.byte_align();
    // Single tile: no tile_start_and_end_present_flag, no tile_size prefix.
    w.write_bytes(tile_data);

    let payload = w.into_bytes();
    write_obu(out, OBU_FRAME, &payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_level_idx_matches_av1_max_pic_size_bounds() {
        assert_eq!(seq_level_idx(1280, 800), 8); // Level 4.0
        assert_eq!(seq_level_idx(2048, 1152), 8); // Level 4.0 boundary
        assert_eq!(seq_level_idx(3840, 2160), 12); // Level 5.0
        assert_eq!(seq_level_idx(4096, 2304), 16); // Level 6.0 (> 8,912,896 px)
    }
}
