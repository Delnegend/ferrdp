// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! ITU-T H.265 (HEVC Main Profile) Annex-B RBSP bit writer for VA-API packed headers
//! (VPS, SPS with full-range BT.709 VUI and 1-ref short-term RPS, PPS, and IDR/P slice headers).

use crate::bitstream::{BitWriter, PackedNal};

/// HEVC NAL unit type for coded slice segment of a trailing reference picture (`TRAIL_R`).
pub const NAL_TRAIL_R: u8 = 1;
/// HEVC NAL unit type for coded slice segment of an IDR picture (`IDR_W_RADL`).
pub const NAL_IDR_W_RADL: u8 = 19;
/// HEVC NAL unit type for Video Parameter Set (`VPS_NUT`).
pub const NAL_VPS: u8 = 32;
/// HEVC NAL unit type for Sequence Parameter Set (`SPS_NUT`).
pub const NAL_SPS: u8 = 33;
/// HEVC NAL unit type for Picture Parameter Set (`PPS_NUT`).
pub const NAL_PPS: u8 = 34;

/// HEVC `general_profile_idc` for Main Profile (8-bit 4:2:0).
pub const HEVC_PROFILE_MAIN: u8 = 1;
/// HEVC `general_level_idc` for Level 5.1 (`5.1 * 30 = 153`, supports up to 4K 60fps).
pub const HEVC_LEVEL_5_1: u8 = 153;

/// HEVC `slice_type` for P-slices (`P = 1` per ITU-T H.265 Table 7-7).
pub const HEVC_SLICE_TYPE_P: u8 = 1;
/// HEVC `slice_type` for I-slices (`I = 2` per ITU-T H.265 Table 7-7).
pub const HEVC_SLICE_TYPE_I: u8 = 2;

/// Encodes the 2-byte HEVC `nal_unit_header()` (`nuh_layer_id = 0`, `nuh_temporal_id_plus1 = 1`).
#[must_use]
const fn hevc_nal_header(nal_unit_type: u8) -> [u8; 2] {
    [(nal_unit_type & 0x3F) << 1, 0x01]
}

/// Writes `profile_tier_level(1, 0)` for HEVC Main Profile, Main Tier, Level 5.1.
fn write_profile_tier_level(w: &mut BitWriter) {
    // general_profile_space (2) = 0, general_tier_flag (1) = 0, general_profile_idc (5) = 1 (Main)
    w.write_bits(0, 2);
    w.write_bit(false);
    w.write_bits(u32::from(HEVC_PROFILE_MAIN), 5);
    // general_profile_compatibility_flag[0..32]: bit 1 set (Main profile compatible).
    w.write_bits(1u32 << 30, 32);
    // general_progressive_source_flag = 1, interlaced = 0, non_packed = 1, frame_only = 1
    w.write_bit(true);
    w.write_bit(false);
    w.write_bit(true);
    w.write_bit(true);
    // general_reserved_zero_44bits = 0
    w.write_bits(0, 32);
    w.write_bits(0, 12);
    // general_level_idc = 153 (Level 5.1)
    w.write_bits(u32::from(HEVC_LEVEL_5_1), 8);
}

/// Parameters encoded into the HEVC Main Profile SPS NAL unit.
#[derive(Debug, Clone, Copy)]
pub struct HevcSpsParams {
    /// Coded picture width in luma samples (multiple of `MinCbSizeY`).
    pub coded_width: u16,
    /// Coded picture height in luma samples (multiple of `MinCbSizeY`).
    pub coded_height: u16,
    /// Right conformance crop offset in 4:2:0 crop units (`2` pixels per unit).
    pub crop_right: u32,
    /// Bottom conformance crop offset in 4:2:0 crop units (`2` pixels per unit).
    pub crop_bottom: u32,
    /// Target frame rate in frames per second for VUI/VPS timing info.
    pub fps: u32,
    /// `log2_min_luma_coding_block_size_minus3` (`0` = 8x8).
    pub log2_min_cb_minus3: u8,
    /// `log2_diff_max_min_luma_coding_block_size` (`3` = 64x64 CTU when min is 8x8).
    pub log2_diff_max_min_cb: u8,
    /// `log2_min_luma_transform_block_size_minus2` (`0` = 4x4).
    pub log2_min_tb_minus2: u8,
    /// `log2_diff_max_min_luma_transform_block_size` (`3` = 32x32 TB when min is 4x4).
    pub log2_diff_max_min_tb: u8,
    /// `max_transform_hierarchy_depth_inter`.
    pub max_transform_hierarchy_depth_inter: u8,
    /// `max_transform_hierarchy_depth_intra`.
    pub max_transform_hierarchy_depth_intra: u8,
}

/// Builds a packed HEVC Video Parameter Set (`VPS`, `nal_unit_type = 32`).
#[must_use]
pub fn build_vps(fps: u32) -> PackedNal {
    let mut w = BitWriter::new();
    // vps_video_parameter_set_id (4) = 0
    w.write_bits(0, 4);
    // vps_base_layer_internal_flag = 1, vps_base_layer_available_flag = 1
    w.write_bit(true);
    w.write_bit(true);
    // vps_max_layers_minus1 (6) = 0, vps_max_sub_layers_minus1 (3) = 0, vps_temporal_id_nesting_flag = 1
    w.write_bits(0, 6);
    w.write_bits(0, 3);
    w.write_bit(true);
    // vps_reserved_0xffff_16bits
    w.write_bits(0xFFFF, 16);

    write_profile_tier_level(&mut w);

    // vps_sub_layer_ordering_info_present_flag = 0
    w.write_bit(false);
    // vps_max_dec_pic_buffering_minus1[0] = 1 (1 ref + 1 curr)
    w.write_ue(1);
    // vps_max_num_reorder_pics[0] = 0 (zero-latency IPPP)
    w.write_ue(0);
    // vps_max_latency_increase_plus1[0] = 0
    w.write_ue(0);
    // vps_max_layer_id (6) = 0, vps_num_layer_sets_minus1 = 0
    w.write_bits(0, 6);
    w.write_ue(0);
    // vps_timing_info_present_flag = 1
    w.write_bit(true);
    w.write_bits(1, 32);
    w.write_bits(fps.max(1), 32);
    // vps_poc_proportional_to_timing_flag = 0, vps_num_hrd_parameters = 0
    w.write_bit(false);
    w.write_ue(0);
    // vps_extension_flag = 0
    w.write_bit(false);
    w.write_rbsp_trailing_bits();

    w.into_annex_b_header(&hevc_nal_header(NAL_VPS))
}

/// Builds a packed HEVC Sequence Parameter Set (`SPS`, `nal_unit_type = 33`) with full-range
/// BT.709 VUI and a single short-term reference picture set (`delta_poc = -1`).
#[must_use]
pub fn build_hevc_sps(params: HevcSpsParams) -> PackedNal {
    let mut w = BitWriter::new();
    // sps_video_parameter_set_id (4) = 0
    w.write_bits(0, 4);
    // sps_max_sub_layers_minus1 (3) = 0, sps_temporal_id_nesting_flag = 1
    w.write_bits(0, 3);
    w.write_bit(true);

    write_profile_tier_level(&mut w);

    // sps_seq_parameter_set_id = 0, chroma_format_idc = 1 (4:2:0)
    w.write_ue(0);
    w.write_ue(1);
    w.write_ue(u32::from(params.coded_width));
    w.write_ue(u32::from(params.coded_height));

    let has_crop = params.crop_right > 0 || params.crop_bottom > 0;
    w.write_bit(has_crop);
    if has_crop {
        w.write_ue(0);
        w.write_ue(params.crop_right);
        w.write_ue(0);
        w.write_ue(params.crop_bottom);
    }

    // bit_depth_luma_minus8 = 0, bit_depth_chroma_minus8 = 0
    w.write_ue(0);
    w.write_ue(0);
    // log2_max_pic_order_cnt_lsb_minus4 = 4 (8-bit POC LSB, MaxPicOrderCntLsb = 256)
    w.write_ue(4);
    // sps_sub_layer_ordering_info_present_flag = 0
    w.write_bit(false);
    // sps_max_dec_pic_buffering_minus1[0] = 1, reorder = 0, latency_increase = 0
    w.write_ue(1);
    w.write_ue(0);
    w.write_ue(0);

    // Coding & transform block hierarchy
    w.write_ue(u32::from(params.log2_min_cb_minus3));
    w.write_ue(u32::from(params.log2_diff_max_min_cb));
    w.write_ue(u32::from(params.log2_min_tb_minus2));
    w.write_ue(u32::from(params.log2_diff_max_min_tb));
    w.write_ue(u32::from(params.max_transform_hierarchy_depth_inter));
    w.write_ue(u32::from(params.max_transform_hierarchy_depth_intra));

    // scaling_list_enabled = 0, amp_enabled = 0, sample_adaptive_offset_enabled = 0, pcm_enabled = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);

    // num_short_term_ref_pic_sets = 1: st_ref_pic_set(0) with 1 negative ref at delta_poc = -1.
    w.write_ue(1);
    w.write_ue(1); // num_negative_pics = 1
    w.write_ue(0); // num_positive_pics = 0
    w.write_ue(0); // delta_poc_s0_minus1[0] = 0 -> delta_poc = -1
    w.write_bit(true); // used_by_curr_pic_s0_flag[0] = 1

    // long_term_ref_pics_present = 0, sps_temporal_mvp_enabled = 0, strong_intra_smoothing = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);

    // vui_parameters_present_flag = 1
    w.write_bit(true);
    // aspect_ratio_info_present = 0, overscan_info_present = 0
    w.write_bit(false);
    w.write_bit(false);
    // video_signal_type_present_flag = 1 (full-range BT.709 matching MS-RDPEGFX)
    w.write_bit(true);
    w.write_bits(5, 3); // video_format = Unspecified
    w.write_bit(true); // video_full_range_flag = 1
    w.write_bit(true); // colour_description_present_flag = 1
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(1, 8); // transfer_characteristics = BT.709
    w.write_bits(1, 8); // matrix_coeffs = BT.709
    // chroma_loc_info_present = 0, neutral_chroma_indication = 0, field_seq = 0, frame_field_info = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);
    // default_display_window_flag = 0
    w.write_bit(false);
    // vui_timing_info_present_flag = 1
    w.write_bit(true);
    w.write_bits(1, 32);
    w.write_bits(params.fps.max(1), 32);
    w.write_bit(false); // vui_poc_proportional_to_timing_flag = 0
    w.write_bit(false); // vui_hrd_parameters_present_flag = 0
    // bitstream_restriction_flag = 1
    w.write_bit(true);
    w.write_bit(false); // tiles_fixed_structure_flag = 0
    w.write_bit(true); // motion_vectors_over_pic_boundaries_flag = 1
    w.write_bit(true); // restricted_ref_pic_lists_flag = 1
    w.write_ue(0); // min_spatial_segmentation_idc = 0
    w.write_ue(0); // max_bytes_per_pic_denom = 0
    w.write_ue(0); // max_bits_per_min_cu_denom = 0
    w.write_ue(15); // log2_max_mv_length_horizontal = 15
    w.write_ue(15); // log2_max_mv_length_vertical = 15

    // sps_extension_present_flag = 0
    w.write_bit(false);
    w.write_rbsp_trailing_bits();

    w.into_annex_b_header(&hevc_nal_header(NAL_SPS))
}

/// Builds a packed HEVC Picture Parameter Set (`PPS`, `nal_unit_type = 34`).
#[must_use]
pub fn build_hevc_pps(init_qp: u8, cu_qp_delta_enabled: bool) -> PackedNal {
    let mut w = BitWriter::new();
    // pps_pic_parameter_set_id = 0, pps_seq_parameter_set_id = 0
    w.write_ue(0);
    w.write_ue(0);
    // dependent_slice_segments_enabled = 0, output_flag_present = 0, num_extra_slice_header_bits = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_bits(0, 3);
    // sign_data_hiding_enabled = 0, cabac_init_present = 0
    w.write_bit(false);
    w.write_bit(false);
    // num_ref_idx_l0_default_active_minus1 = 0, num_ref_idx_l1_default_active_minus1 = 0
    w.write_ue(0);
    w.write_ue(0);
    // init_qp_minus26
    w.write_se(i32::from(init_qp).saturating_sub(26));
    // constrained_intra_pred = 0, transform_skip_enabled = 0
    w.write_bit(false);
    w.write_bit(false);
    // cu_qp_delta_enabled_flag
    w.write_bit(cu_qp_delta_enabled);
    if cu_qp_delta_enabled {
        w.write_ue(0); // diff_cu_qp_delta_depth = 0
    }
    // pps_cb_qp_offset = 0, pps_cr_qp_offset = 0, pps_slice_chroma_qp_offsets_present = 0
    w.write_se(0);
    w.write_se(0);
    w.write_bit(false);
    // weighted_pred = 0, weighted_bipred = 0, transquant_bypass = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_bit(false);
    // tiles_enabled = 0, entropy_coding_sync_enabled = 0
    w.write_bit(false);
    w.write_bit(false);
    // pps_loop_filter_across_slices_enabled_flag = 1
    w.write_bit(true);
    // deblocking_filter_control_present_flag = 1
    w.write_bit(true);
    // deblocking_filter_override_enabled = 0, pps_deblocking_filter_disabled = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_se(0); // pps_beta_offset_div2 = 0
    w.write_se(0); // pps_tc_offset_div2 = 0
    // pps_scaling_list_data_present = 0, lists_modification_present = 0
    w.write_bit(false);
    w.write_bit(false);
    // log2_parallel_merge_level_minus2 = 0
    w.write_ue(0);
    // slice_segment_header_extension_present = 0, pps_extension_present = 0
    w.write_bit(false);
    w.write_bit(false);
    w.write_rbsp_trailing_bits();

    w.into_annex_b_header(&hevc_nal_header(NAL_PPS))
}

/// Builds a packed HEVC slice segment header for either an `IDR_W_RADL` keyframe or
/// a `TRAIL_R` P-frame referencing SPS short-term RPS `0` (`delta_poc = -1`).
#[must_use]
pub fn build_hevc_slice_header(is_idr: bool, poc_lsb: u8, slice_qp_delta: i8) -> PackedNal {
    let mut w = BitWriter::new();
    // first_slice_segment_in_pic_flag = 1
    w.write_bit(true);
    if is_idr {
        // no_output_of_prior_pics_flag = 0
        w.write_bit(false);
    }
    // slice_pic_parameter_set_id = 0
    w.write_ue(0);
    // slice_type: I = 2, P = 1
    w.write_ue(if is_idr {
        u32::from(HEVC_SLICE_TYPE_I)
    } else {
        u32::from(HEVC_SLICE_TYPE_P)
    });

    if !is_idr {
        // slice_pic_order_cnt_lsb (8 bits; log2_max_pic_order_cnt_lsb_minus4 + 4 = 8)
        w.write_bits(u32::from(poc_lsb), 8);
        // short_term_ref_pic_set_sps_flag = 1 (uses SPS RPS #0; idx omitted when num_rps == 1)
        w.write_bit(true);
        // num_ref_idx_active_override_flag = 0 (1 active L0 ref from PPS default)
        w.write_bit(false);
        // five_minus_max_num_merge_cand = 0 (MaxNumMergeCand = 5)
        w.write_ue(0);
    }

    // slice_qp_delta
    w.write_se(i32::from(slice_qp_delta));
    // slice_loop_filter_across_slices_enabled_flag = 1
    w.write_bit(true);
    // byte_alignment() at end of slice_segment_header()
    w.write_rbsp_trailing_bits();

    let nal_type = if is_idr { NAL_IDR_W_RADL } else { NAL_TRAIL_R };
    w.into_annex_b_header(&hevc_nal_header(nal_type))
}

/// Extracts `(nal_unit_type, start_code_plus_payload_len)` for every Annex-B HEVC NAL unit
/// in `annex_b`. Useful for regression assertions on GPU-emitted bitstreams.
#[cfg(test)]
#[must_use]
pub fn parse_hevc_nal_types(annex_b: &[u8]) -> Vec<(u8, usize)> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i.saturating_add(2) < annex_b.len() {
        let is_4 = i.saturating_add(3) < annex_b.len()
            && annex_b.get(i..i.saturating_add(4)) == Some(&[0x00, 0x00, 0x00, 0x01]);
        let is_3 = annex_b.get(i..i.saturating_add(3)) == Some(&[0x00, 0x00, 0x01]);
        if is_4 {
            starts.push((i, 4usize));
            i = i.saturating_add(4);
        } else if is_3 {
            starts.push((i, 3usize));
            i = i.saturating_add(3);
        } else {
            i = i.saturating_add(1);
        }
    }

    let mut out = Vec::with_capacity(starts.len());
    for (idx, &(start, sc_len)) in starts.iter().enumerate() {
        let end = starts
            .get(idx.saturating_add(1))
            .map_or(annex_b.len(), |&(next_start, _)| next_start);
        if let Some(&hdr0) = annex_b.get(start.saturating_add(sc_len)) {
            let nal_type = (hdr0 >> 1) & 0x3F;
            out.push((nal_type, end.saturating_sub(start)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_hevc_vps_sps_pps_and_slice_headers() {
        let vps = build_vps(60);
        assert_eq!(vps.bytes.get(..6), Some(&[0, 0, 0, 1, 0x40, 0x01][..]));
        assert_eq!(
            usize::try_from(vps.bit_length).unwrap_or(0),
            vps.bytes.len() * 8
        );

        let sps = build_hevc_sps(HevcSpsParams {
            coded_width: 1920,
            coded_height: 1088,
            crop_right: 0,
            crop_bottom: 4,
            fps: 60,
            log2_min_cb_minus3: 0,
            log2_diff_max_min_cb: 3,
            log2_min_tb_minus2: 0,
            log2_diff_max_min_tb: 3,
            max_transform_hierarchy_depth_inter: 2,
            max_transform_hierarchy_depth_intra: 2,
        });
        assert_eq!(sps.bytes.get(..6), Some(&[0, 0, 0, 1, 0x42, 0x01][..]));

        let pps = build_hevc_pps(24, false);
        assert_eq!(pps.bytes.get(..6), Some(&[0, 0, 0, 1, 0x44, 0x01][..]));

        let idr = build_hevc_slice_header(true, 0, 0);
        assert_eq!(idr.bytes.get(..6), Some(&[0, 0, 0, 1, 0x26, 0x01][..]));

        let p = build_hevc_slice_header(false, 1, 2);
        assert_eq!(p.bytes.get(..6), Some(&[0, 0, 0, 1, 0x02, 0x01][..]));

        let mut combined = Vec::new();
        combined.extend_from_slice(&vps.bytes);
        combined.extend_from_slice(&sps.bytes);
        combined.extend_from_slice(&pps.bytes);
        combined.extend_from_slice(&idr.bytes);
        let parsed = parse_hevc_nal_types(&combined);
        let types: Vec<u8> = parsed.iter().map(|&(t, _)| t).collect();
        assert_eq!(types, vec![NAL_VPS, NAL_SPS, NAL_PPS, NAL_IDR_W_RADL]);
        let total_len: usize = parsed.iter().map(|&(_, l)| l).sum();
        assert_eq!(total_len, combined.len());
    }

    #[test]
    fn golden_hevc_vps_and_pps_wire_bytes() {
        let vps = build_vps(60);
        let pps = build_hevc_pps(24, false);
        assert_emulation_safe(&vps.bytes);
        assert_emulation_safe(&pps.bytes);
        assert_eq!(
            vps.bytes,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x40, 0x00, 0x00,
                0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x99, 0x2C, 0x0C, 0x00,
                0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF1, 0x40,
            ]
        );
        assert_eq!(
            pps.bytes,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC0, 0x65, 0x18, 0x19, 0x92
            ]
        );
    }

    /// Verifies `nal_bytes` starts with `00 00 00 01` and has no unescaped start codes in payload.
    fn assert_emulation_safe(nal_bytes: &[u8]) {
        assert_eq!(nal_bytes.get(..4), Some(&[0, 0, 0, 1][..]));
        if let Some(body) = nal_bytes.get(4..) {
            for win in body.windows(3) {
                assert!(
                    !matches!(win, [0, 0, 0..=2]),
                    "forbidden unescaped start-code sequence {win:?} in HEVC NAL"
                );
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn proptest_hevc_nals_are_emulation_safe_and_parseable(
            mb_w in 4u16..=240,
            mb_h in 4u16..=135,
            crop_right in 0u32..=7,
            crop_bottom in 0u32..=7,
            fps in 1u32..=240,
            qp in 0u8..=51,
            cu_qp_delta in proptest::prelude::any::<bool>(),
            is_idr in proptest::prelude::any::<bool>(),
            poc_lsb in 0u8..=255,
            qp_delta in -24i8..=24,
        ) {
            let vps = build_vps(fps);
            let sps = build_hevc_sps(HevcSpsParams {
                coded_width: mb_w.saturating_mul(16),
                coded_height: mb_h.saturating_mul(16),
                crop_right,
                crop_bottom,
                fps,
                log2_min_cb_minus3: 0,
                log2_diff_max_min_cb: 3,
                log2_min_tb_minus2: 0,
                log2_diff_max_min_tb: 3,
                max_transform_hierarchy_depth_inter: 2,
                max_transform_hierarchy_depth_intra: 2,
            });
            let pps = build_hevc_pps(qp, cu_qp_delta);
            let slice = build_hevc_slice_header(is_idr, poc_lsb, qp_delta);

            for nal in [&vps, &sps, &pps, &slice] {
                assert_emulation_safe(&nal.bytes);
            }

            let mut au = Vec::new();
            au.extend_from_slice(&vps.bytes);
            au.extend_from_slice(&sps.bytes);
            au.extend_from_slice(&pps.bytes);
            au.extend_from_slice(&slice.bytes);
            let parsed = parse_hevc_nal_types(&au);
            let expected_vcl = if is_idr { NAL_IDR_W_RADL } else { NAL_TRAIL_R };
            let types: Vec<u8> = parsed.iter().map(|&(t, _)| t).collect();
            proptest::prop_assert_eq!(types, vec![NAL_VPS, NAL_SPS, NAL_PPS, expected_vcl]);
            let total: usize = parsed.iter().map(|&(_, len)| len).sum();
            proptest::prop_assert_eq!(total, au.len());
        }
    }
}
