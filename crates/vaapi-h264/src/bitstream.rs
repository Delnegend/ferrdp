// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! ITU-T H.264 Annex-B RBSP bit writer for Constrained Baseline packed headers
//! (SPS with full-range BT.709 VUI, PPS, and I/P slice headers).

/// Packed Annex-B NAL unit payload paired with its exact significant bit length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedNal {
    /// Emulation-prevented Annex-B bytes starting with `00 00 00 01`.
    pub bytes: Vec<u8>,
    /// Exact bit length passed to `VAEncPackedHeaderParameterBuffer::bit_length`.
    pub bit_length: u32,
}

/// Bit-level writer for H.264 Raw Byte Sequence Payload (RBSP) syntax elements.
struct BitWriter {
    /// Raw RBSP bytes prior to emulation-prevention escaping.
    buf: Vec<u8>,
    /// Number of valid bits currently written in the last byte (`0..=8`).
    bits_in_last: u8,
}

impl BitWriter {
    /// Creates an empty bit writer.
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64),
            bits_in_last: 0,
        }
    }

    /// Appends a single bit (`0` or `1`).
    fn write_bit(&mut self, bit: bool) {
        if self.bits_in_last == 0 || self.bits_in_last == 8 {
            self.buf.push(0);
            self.bits_in_last = 0;
        }
        if bit && let Some(last) = self.buf.last_mut() {
            let shift = 7u8.saturating_sub(self.bits_in_last);
            *last |= 1u8 << shift;
        }
        self.bits_in_last = self.bits_in_last.saturating_add(1);
    }

    /// Appends the least-significant `count` bits of `value` in MSB-first order.
    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            let bit = ((value >> shift) & 1) != 0;
            self.write_bit(bit);
        }
    }

    /// Appends an unsigned Exp-Golomb code `ue(v)`.
    fn write_ue(&mut self, value: u32) {
        let code_num = u64::from(value).saturating_add(1);
        let leading_zeros = 63u32.saturating_sub(code_num.leading_zeros());
        for _ in 0..leading_zeros {
            self.write_bit(false);
        }
        for shift in (0..=leading_zeros).rev() {
            let bit = ((code_num >> shift) & 1) != 0;
            self.write_bit(bit);
        }
    }

    /// Appends a signed Exp-Golomb code `se(v)`.
    fn write_se(&mut self, value: i32) {
        let mapped = if value <= 0 {
            value.unsigned_abs().saturating_mul(2)
        } else {
            value.unsigned_abs().saturating_mul(2).saturating_sub(1)
        };
        self.write_ue(mapped);
    }

    /// Appends `rbsp_trailing_bits()` (`rbsp_stop_one_bit` followed by zero alignment bits).
    fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        while self.bits_in_last != 0 && self.bits_in_last < 8 {
            self.write_bit(false);
        }
    }

    /// Total number of significant bits written to the RBSP buffer.
    fn bit_len(&self) -> usize {
        if self.buf.is_empty() {
            return 0;
        }
        self.buf
            .len()
            .saturating_sub(1)
            .saturating_mul(8)
            .saturating_add(usize::from(self.bits_in_last))
    }

    /// Wraps the RBSP payload in a 4-byte Annex-B start code and `nal_header`, applying
    /// H.264 start-code emulation prevention (`00 00 03`) and computing `bit_length`.
    fn into_annex_b(self, nal_header: u8) -> PackedNal {
        let raw_bits = self.bit_len();
        let trailing_pad_bits = if self.bits_in_last == 0 || self.bits_in_last == 8 {
            0usize
        } else {
            usize::from(8u8.saturating_sub(self.bits_in_last))
        };

        let mut out = Vec::with_capacity(self.buf.len().saturating_add(8));
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_header]);

        let mut zero_run = 0u8;
        let mut inserted_epb = 0usize;
        for byte in self.buf {
            if zero_run == 2 && byte <= 0x03 {
                out.push(0x03);
                inserted_epb = inserted_epb.saturating_add(1);
                zero_run = 0;
            }
            out.push(byte);
            if byte == 0x00 {
                zero_run = zero_run.saturating_add(1);
            } else {
                zero_run = 0;
            }
        }

        // Prefix is 4-byte start code + 1-byte NAL header = 40 bits.
        let total_bits = 40usize
            .saturating_add(raw_bits)
            .saturating_add(inserted_epb.saturating_mul(8));
        debug_assert_eq!(
            out.len()
                .saturating_mul(8)
                .saturating_sub(trailing_pad_bits),
            total_bits
        );
        let bit_length = u32::try_from(total_bits).unwrap_or(u32::MAX);
        PackedNal {
            bytes: out,
            bit_length,
        }
    }
}

/// Parameters encoded into the H.264 Constrained Baseline SPS NAL unit.
#[derive(Debug, Clone, Copy)]
pub struct SpsParams {
    /// Coded picture width in 16x16 macroblocks.
    pub width_in_mbs: u16,
    /// Coded picture height in 16x16 macroblocks.
    pub height_in_mbs: u16,
    /// Right crop offset in 4:2:0 crop units (2 pixels per unit).
    pub crop_right: u32,
    /// Bottom crop offset in 4:2:0 crop units (2 pixels per unit).
    pub crop_bottom: u32,
    /// Target frame rate in frames per second for VUI timing info.
    pub fps: u32,
    /// Maximum number of short-term reference frames kept in the DPB (`1` for AVC420, `2` for AVC444).
    pub max_num_ref_frames: u32,
}

/// Builds a packed H.264 Constrained Baseline SPS NAL unit with full-range BT.709 VUI
/// and zero-reorder low-delay bitstream restriction flags.
#[must_use]
pub fn build_sps(params: SpsParams) -> PackedNal {
    let mut w = BitWriter::new();
    // profile_idc = 66 (Baseline)
    w.write_bits(66, 8);
    // constraint_set0_flag = 1, constraint_set1_flag = 1 (Constrained Baseline)
    w.write_bits(0b1100_0000, 8);
    // level_idc = 51 (Level 5.1)
    w.write_bits(51, 8);
    // seq_parameter_set_id = 0
    w.write_ue(0);
    // log2_max_frame_num_minus4 = 0 (MaxFrameNum = 16)
    w.write_ue(0);
    // pic_order_cnt_type = 0
    w.write_ue(0);
    // log2_max_pic_order_cnt_lsb_minus4 = 4 (MaxPicOrderCntLsb = 256)
    w.write_ue(4);
    // max_num_ref_frames (1 for AVC420, 2 for single-stream interleaved AVC444)
    let max_refs = params.max_num_ref_frames.max(1);
    w.write_ue(max_refs);
    // gaps_in_frame_num_value_allowed_flag = 0
    w.write_bit(false);
    // pic_width_in_mbs_minus1, pic_height_in_map_units_minus1
    w.write_ue(u32::from(params.width_in_mbs.saturating_sub(1)));
    w.write_ue(u32::from(params.height_in_mbs.saturating_sub(1)));
    // frame_mbs_only_flag = 1
    w.write_bit(true);
    // direct_8x8_inference_flag = 1
    w.write_bit(true);

    let has_crop = params.crop_right > 0 || params.crop_bottom > 0;
    w.write_bit(has_crop);
    if has_crop {
        w.write_ue(0);
        w.write_ue(params.crop_right);
        w.write_ue(0);
        w.write_ue(params.crop_bottom);
    }

    // vui_parameters_present_flag = 1
    w.write_bit(true);
    // aspect_ratio_info_present_flag = 0
    w.write_bit(false);
    // overscan_info_present_flag = 0
    w.write_bit(false);
    // video_signal_type_present_flag = 1
    w.write_bit(true);
    // video_format = 5 (Unspecified)
    w.write_bits(5, 3);
    // video_full_range_flag = 1 (Full range 0..255 required by MS-RDPEGFX AVC420)
    w.write_bit(true);
    // colour_description_present_flag = 1
    w.write_bit(true);
    // colour_primaries = 1 (BT.709)
    w.write_bits(1, 8);
    // transfer_characteristics = 1 (BT.709)
    w.write_bits(1, 8);
    // matrix_coefficients = 1 (BT.709)
    w.write_bits(1, 8);
    // chroma_loc_info_present_flag = 0
    w.write_bit(false);
    // timing_info_present_flag = 1
    w.write_bit(true);
    // num_units_in_tick = 1, time_scale = 2 * fps
    w.write_bits(1, 32);
    w.write_bits(params.fps.max(1).saturating_mul(2), 32);
    // fixed_frame_rate_flag = 0
    w.write_bit(false);
    // nal_hrd_parameters_present_flag = 0
    w.write_bit(false);
    // vcl_hrd_parameters_present_flag = 0
    w.write_bit(false);
    // pic_struct_present_flag = 0
    w.write_bit(false);
    // bitstream_restriction_flag = 1
    w.write_bit(true);
    // motion_vectors_over_pic_boundaries_flag = 1
    w.write_bit(true);
    // max_bytes_per_pic_denom = 0
    w.write_ue(0);
    // max_bits_per_mb_denom = 0
    w.write_ue(0);
    // log2_max_mv_length_horizontal = 16
    w.write_ue(16);
    // log2_max_mv_length_vertical = 16
    w.write_ue(16);
    // max_num_reorder_frames = 0 (zero-latency IPPP decoding)
    w.write_ue(0);
    // max_dec_frame_buffering
    w.write_ue(max_refs);

    w.write_rbsp_trailing_bits();
    // nal_ref_idc = 3, nal_unit_type = 7 (SPS) -> 0x67
    w.into_annex_b(0x67)
}

/// Builds a packed H.264 Constrained Baseline PPS NAL unit using CAVLC and initial `qp`.
#[must_use]
pub fn build_pps(init_qp: u8) -> PackedNal {
    let mut w = BitWriter::new();
    // pic_parameter_set_id = 0
    w.write_ue(0);
    // seq_parameter_set_id = 0
    w.write_ue(0);
    // entropy_coding_mode_flag = 0 (CAVLC)
    w.write_bit(false);
    // bottom_field_pic_order_in_frame_present_flag = 0
    w.write_bit(false);
    // num_slice_groups_minus1 = 0
    w.write_ue(0);
    // num_ref_idx_l0_default_active_minus1 = 0
    w.write_ue(0);
    // num_ref_idx_l1_default_active_minus1 = 0
    w.write_ue(0);
    // weighted_pred_flag = 0
    w.write_bit(false);
    // weighted_bipred_idc = 0
    w.write_bits(0, 2);
    // pic_init_qp_minus26
    w.write_se(i32::from(init_qp).saturating_sub(26));
    // pic_init_qs_minus26 = 0
    w.write_se(0);
    // chroma_qp_index_offset = 0
    w.write_se(0);
    // deblocking_filter_control_present_flag = 1
    w.write_bit(true);
    // constrained_intra_pred_flag = 0
    w.write_bit(false);
    // redundant_pic_cnt_present_flag = 0
    w.write_bit(false);

    w.write_rbsp_trailing_bits();
    // nal_ref_idc = 3, nal_unit_type = 8 (PPS) -> 0x68
    w.into_annex_b(0x68)
}

/// H.264 slice type and reference selection encoded in a packed slice header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceKind {
    /// Instantaneous Decoder Refresh (IDR) intra slice (`nal_unit_type = 5`, resets DPB).
    Idr,
    /// Non-IDR intra slice (`nal_unit_type = 1`, `slice_type = 2`, keeps prior DPB references).
    IntraNonIdr,
    /// Inter-predicted P-slice (`nal_unit_type = 1`, `slice_type = 0`), optionally selecting
    /// a non-default short-term reference via `ref_pic_list_modification` (`currPicNum - delta`).
    P {
        /// When `Some(delta)` (e.g. `2` for interleaved AVC444), reorders `RefPicList0[0]`
        /// to reference `frame_num - delta` instead of the most recent frame.
        ref_pic_num_delta: Option<u32>,
    },
}

/// Builds a packed H.264 slice header (without trailing RBSP bits) for an IDR, non-IDR I, or P slice.
#[must_use]
pub fn build_slice_header(
    kind: SliceKind,
    frame_num: u16,
    idr_pic_id: u16,
    pic_order_cnt_lsb: u16,
    slice_qp_delta: i8,
) -> PackedNal {
    let is_idr = matches!(kind, SliceKind::Idr);
    let is_intra = matches!(kind, SliceKind::Idr | SliceKind::IntraNonIdr);

    let mut w = BitWriter::new();
    // first_mb_in_slice = 0
    w.write_ue(0);
    // slice_type: 2 = I slice, 0 = P slice
    w.write_ue(if is_intra { 2 } else { 0 });
    // pic_parameter_set_id = 0
    w.write_ue(0);
    // frame_num (4 bits because log2_max_frame_num_minus4 = 0)
    w.write_bits(u32::from(frame_num & 0x0f), 4);
    if is_idr {
        // idr_pic_id
        w.write_ue(u32::from(idr_pic_id));
    }
    // pic_order_cnt_lsb (8 bits because log2_max_pic_order_cnt_lsb_minus4 = 4)
    w.write_bits(u32::from(pic_order_cnt_lsb & 0xff), 8);

    if let SliceKind::P { ref_pic_num_delta } = kind {
        // num_ref_idx_active_override_flag = 0 (use PPS default of 1 active L0 reference)
        w.write_bit(false);
        if let Some(delta) = ref_pic_num_delta.filter(|&d| d > 0) {
            // ref_pic_list_modification_flag_l0 = 1
            w.write_bit(true);
            // modification_of_pic_nums_idc = 0 (subtract abs_diff_pic_num_minus1 + 1)
            w.write_ue(0);
            // abs_diff_pic_num_minus1
            w.write_ue(delta.saturating_sub(1));
            // modification_of_pic_nums_idc = 3 (end of modification loop)
            w.write_ue(3);
        } else {
            // ref_pic_list_modification_flag_l0 = 0
            w.write_bit(false);
        }
    }

    // dec_ref_pic_marking()
    // IDR: no_output_of_prior_pics_flag = 0, long_term_reference_flag = 0
    // Non-IDR reference: adaptive_ref_pic_marking_mode_flag = 0 (sliding window)
    w.write_bit(false);
    if is_idr {
        w.write_bit(false);
    }

    // slice_qp_delta
    w.write_se(i32::from(slice_qp_delta));
    // disable_deblocking_filter_idc = 0 (enabled)
    w.write_ue(0);
    // slice_alpha_c0_offset_div2 = 0
    w.write_se(0);
    // slice_beta_offset_div2 = 0
    w.write_se(0);

    // Note: intentionally no rbsp_trailing_bits(); VA-API appends slice_data() directly at bit_length.
    let nal_header = match kind {
        SliceKind::Idr => 0x65,
        SliceKind::IntraNonIdr => 0x61,
        SliceKind::P { .. } => 0x41,
    };
    w.into_annex_b(nal_header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_sps_pps_and_slice_headers() {
        let sps = build_sps(SpsParams {
            width_in_mbs: 120,
            height_in_mbs: 68,
            crop_right: 0,
            crop_bottom: 4,
            fps: 60,
            max_num_ref_frames: 1,
        });
        assert!(sps.bytes.starts_with(&[0, 0, 0, 1, 0x67, 66, 0xC0, 51]));
        assert_eq!(sps.bit_length % 8, 0);

        let pps = build_pps(24);
        assert!(pps.bytes.starts_with(&[0, 0, 0, 1, 0x68]));
        assert_eq!(pps.bit_length % 8, 0);

        let idr = build_slice_header(SliceKind::Idr, 0, 0, 0, 0);
        assert!(idr.bytes.starts_with(&[0, 0, 0, 1, 0x65]));
        assert!(idr.bit_length > 40);

        let intra_non_idr = build_slice_header(SliceKind::IntraNonIdr, 1, 0, 2, 0);
        assert!(intra_non_idr.bytes.starts_with(&[0, 0, 0, 1, 0x61]));
        assert!(intra_non_idr.bit_length > 40);

        let p_slice = build_slice_header(
            SliceKind::P {
                ref_pic_num_delta: None,
            },
            1,
            0,
            2,
            0,
        );
        assert!(p_slice.bytes.starts_with(&[0, 0, 0, 1, 0x41]));
        assert!(p_slice.bit_length > 40);

        let p_reordered = build_slice_header(
            SliceKind::P {
                ref_pic_num_delta: Some(2),
            },
            2,
            0,
            4,
            0,
        );
        assert!(p_reordered.bytes.starts_with(&[0, 0, 0, 1, 0x41]));
        assert!(p_reordered.bit_length > p_slice.bit_length);
    }
}
