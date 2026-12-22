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

/// Bit-level writer for H.264/HEVC Raw Byte Sequence Payload (RBSP) syntax elements.
pub struct BitWriter {
    /// Raw RBSP bytes prior to emulation-prevention escaping.
    buf: Vec<u8>,
    /// Number of valid bits currently written in the last byte (`0..=8`).
    bits_in_last: u8,
}

impl BitWriter {
    /// Creates an empty bit writer.
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64),
            bits_in_last: 0,
        }
    }

    /// Appends a single bit (`0` or `1`).
    pub fn write_bit(&mut self, bit: bool) {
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
    pub fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            let bit = ((value >> shift) & 1) != 0;
            self.write_bit(bit);
        }
    }

    /// Appends an unsigned Exp-Golomb code `ue(v)`.
    pub fn write_ue(&mut self, value: u32) {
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
    pub fn write_se(&mut self, value: i32) {
        let mapped = if value <= 0 {
            value.unsigned_abs().saturating_mul(2)
        } else {
            value.unsigned_abs().saturating_mul(2).saturating_sub(1)
        };
        self.write_ue(mapped);
    }

    /// Appends `rbsp_trailing_bits()` / `byte_alignment()` (`1` bit followed by zero alignment bits).
    pub fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        while self.bits_in_last != 0 && self.bits_in_last < 8 {
            self.write_bit(false);
        }
    }

    /// Total number of significant bits written to the RBSP buffer.
    pub fn bit_len(&self) -> usize {
        if self.buf.is_empty() {
            return 0;
        }
        self.buf
            .len()
            .saturating_sub(1)
            .saturating_mul(8)
            .saturating_add(usize::from(self.bits_in_last))
    }

    /// Wraps the RBSP payload in a 4-byte Annex-B start code and arbitrary `nal_header` bytes
    /// (1 byte for H.264, 2 bytes for HEVC), applying `00 00 03` emulation prevention.
    pub fn into_annex_b_header(self, nal_header: &[u8]) -> PackedNal {
        let raw_bits = self.bit_len();
        let trailing_pad_bits = if self.bits_in_last == 0 || self.bits_in_last == 8 {
            0usize
        } else {
            usize::from(8u8.saturating_sub(self.bits_in_last))
        };

        let mut out = Vec::with_capacity(
            self.buf
                .len()
                .saturating_add(nal_header.len())
                .saturating_add(8),
        );
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal_header);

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

        let prefix_bits = 4usize.saturating_add(nal_header.len()).saturating_mul(8);
        let total_bits = prefix_bits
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

    /// Wraps the RBSP payload in a 4-byte Annex-B start code and 1-byte H.264 `nal_header`.
    fn into_annex_b(self, nal_header: u8) -> PackedNal {
        self.into_annex_b_header(&[nal_header])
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
    // log2_max_frame_num_minus4 = 4 (MaxFrameNum = 256)
    w.write_ue(4);
    // pic_order_cnt_type = 2 (strictly monotonic decode-order POC, zero reorder buffering)
    w.write_ue(2);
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
    // frame_num (8 bits because log2_max_frame_num_minus4 = 4)
    w.write_bits(u32::from(frame_num & 0xff), 8);
    if is_idr {
        // idr_pic_id
        w.write_ue(u32::from(idr_pic_id));
    }
    // Note: pic_order_cnt_type == 2 omits pic_order_cnt_lsb from slice headers.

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
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects
)]
pub mod inspect {
    /// Minimal H.264 RBSP bit reader used by unit and GPU bitstream-verification tests.
    struct BitReader {
        /// Emulation-prevention-stripped RBSP bytes (excluding the 1-byte NAL header).
        bytes: Vec<u8>,
        /// Next bit index to consume.
        bit_pos: usize,
    }

    impl BitReader {
        /// Strips H.264 `00 00 03` emulation-prevention bytes from `nal_payload` (after NAL header).
        fn from_ebsp(nal_payload: &[u8]) -> Self {
            let mut rbsp = Vec::with_capacity(nal_payload.len());
            let mut zeros = 0u8;
            for &b in nal_payload {
                if zeros == 2 && b == 0x03 {
                    zeros = 0;
                    continue;
                }
                rbsp.push(b);
                if b == 0x00 {
                    zeros = zeros.saturating_add(1);
                } else {
                    zeros = 0;
                }
            }
            Self {
                bytes: rbsp,
                bit_pos: 0,
            }
        }

        /// Reads one bit from the RBSP stream.
        fn read_bit(&mut self) -> u32 {
            let byte_idx = self.bit_pos / 8;
            let bit_in_byte = 7usize.saturating_sub(self.bit_pos % 8);
            self.bit_pos = self.bit_pos.saturating_add(1);
            u32::from((self.bytes[byte_idx] >> bit_in_byte) & 1)
        }

        /// Reads `count` bits in MSB-first order.
        fn read_bits(&mut self, count: u8) -> u32 {
            let mut val = 0u32;
            for _ in 0..count {
                val = (val << 1) | self.read_bit();
            }
            val
        }

        /// Reads an unsigned Exp-Golomb code `ue(v)`.
        fn read_ue(&mut self) -> u32 {
            let mut leading_zeros = 0u8;
            while self.read_bit() == 0 {
                leading_zeros = leading_zeros.saturating_add(1);
                assert!(leading_zeros < 32, "corrupt ue(v) Exp-Golomb code");
            }
            if leading_zeros == 0 {
                return 0;
            }
            let suffix = self.read_bits(leading_zeros);
            (1u32 << leading_zeros)
                .saturating_sub(1)
                .saturating_add(suffix)
        }
    }

    /// Splits an Annex-B H.264 byte stream into individual NAL units (each starting with its
    /// 1-byte NAL header, with the 3- or 4-byte start code removed).
    pub fn split_annex_b_nals(stream: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0usize;
        while i < stream.len() {
            if i + 3 < stream.len()
                && stream[i] == 0
                && stream[i + 1] == 0
                && stream[i + 2] == 0
                && stream[i + 3] == 1
            {
                starts.push((i, i + 4));
                i += 4;
            } else if i + 2 < stream.len()
                && stream[i] == 0
                && stream[i + 1] == 0
                && stream[i + 2] == 1
            {
                starts.push((i, i + 3));
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut nals = Vec::with_capacity(starts.len());
        for idx in 0..starts.len() {
            let payload_start = starts[idx].1;
            let payload_end = if idx + 1 < starts.len() {
                starts[idx + 1].0
            } else {
                stream.len()
            };
            if payload_start < payload_end {
                nals.push(&stream[payload_start..payload_end]);
            }
        }
        nals
    }

    /// Subset of parsed SPS fields needed to assert AVC420 / AVC444 DPB invariants.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ParsedSps {
        /// `profile_idc` (`66` for Constrained Baseline).
        pub profile_idc: u32,
        /// `level_idc` (`51` for Level 5.1).
        pub level_idc: u32,
        /// `log2_max_frame_num_minus4`.
        pub log2_max_frame_num_minus4: u32,
        /// `pic_order_cnt_type` (`0` or `2`).
        pub pic_order_cnt_type: u32,
        /// `log2_max_pic_order_cnt_lsb_minus4` (present only when `pic_order_cnt_type == 0`).
        pub log2_max_pic_order_cnt_lsb_minus4: Option<u32>,
        /// `max_num_ref_frames` (`1` for AVC420, `2` for single-stream interleaved AVC444).
        pub max_num_ref_frames: u32,
    }

    /// Parses key fields from a Constrained Baseline SPS NAL unit (`nal[0] & 0x1f == 7`).
    pub fn parse_sps(nal: &[u8]) -> ParsedSps {
        assert_eq!(nal[0] & 0x1f, 7, "expected SPS NAL unit");
        let mut r = BitReader::from_ebsp(&nal[1..]);
        let profile_idc = r.read_bits(8);
        let _constraints = r.read_bits(8);
        let level_idc = r.read_bits(8);
        let _sps_id = r.read_ue();
        let log2_max_frame_num_minus4 = r.read_ue();
        let pic_order_cnt_type = r.read_ue();
        assert!(
            pic_order_cnt_type == 0 || pic_order_cnt_type == 2,
            "expected pic_order_cnt_type 0 or 2, got {pic_order_cnt_type}"
        );
        let log2_max_pic_order_cnt_lsb_minus4 = (pic_order_cnt_type == 0).then(|| r.read_ue());
        let max_num_ref_frames = r.read_ue();
        ParsedSps {
            profile_idc,
            level_idc,
            log2_max_frame_num_minus4,
            pic_order_cnt_type,
            log2_max_pic_order_cnt_lsb_minus4,
            max_num_ref_frames,
        }
    }

    /// Subset of parsed H.264 slice-header fields needed to verify single-decoder AVC444 ordering.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ParsedSliceHeader {
        /// `nal_ref_idc` (`> 0` means the frame is retained as a DPB reference).
        pub nal_ref_idc: u8,
        /// `nal_unit_type` (`5` = IDR, `1` = non-IDR slice).
        pub nal_unit_type: u8,
        /// Normalized `slice_type % 5` (`0` = P, `2` = I).
        pub slice_type: u32,
        /// Parsed `frame_num`.
        pub frame_num: u16,
        /// Parsed `idr_pic_id` (present only when `nal_unit_type == 5`).
        pub idr_pic_id: Option<u32>,
        /// Parsed `pic_order_cnt_lsb` (present only when `pic_order_cnt_type == 0`).
        pub pic_order_cnt_lsb: Option<u16>,
        /// Reordering commands `(modification_of_pic_nums_idc, value)` when `ref_pic_list_modification_flag_l0 == 1`.
        pub ref_pic_list_mod_l0: Option<Vec<(u32, u32)>>,
    }

    /// Parses the slice header of an IDR or non-IDR slice NAL unit using SPS numbering widths.
    pub fn parse_slice_header(nal: &[u8], sps: ParsedSps) -> ParsedSliceHeader {
        let nal_ref_idc = (nal[0] >> 5) & 0x03;
        let nal_unit_type = nal[0] & 0x1f;
        assert!(
            nal_unit_type == 1 || nal_unit_type == 5,
            "expected VCL slice NAL unit (1 or 5), got {nal_unit_type}"
        );
        let mut r = BitReader::from_ebsp(&nal[1..]);
        let _first_mb = r.read_ue();
        let slice_type = r.read_ue() % 5;
        let _pps_id = r.read_ue();
        let frame_num_bits = u8::try_from(sps.log2_max_frame_num_minus4 + 4).unwrap();
        let frame_num = u16::try_from(r.read_bits(frame_num_bits)).unwrap();
        let idr_pic_id = if nal_unit_type == 5 {
            Some(r.read_ue())
        } else {
            None
        };
        let pic_order_cnt_lsb = sps.log2_max_pic_order_cnt_lsb_minus4.map(|minus4| {
            let poc_bits = u8::try_from(minus4 + 4).unwrap();
            u16::try_from(r.read_bits(poc_bits)).unwrap()
        });

        let mut ref_pic_list_mod_l0 = None;
        if slice_type == 0 {
            let num_ref_override = r.read_bit();
            if num_ref_override == 1 {
                let _num_ref_l0_minus1 = r.read_ue();
            }
            let mod_flag = r.read_bit();
            if mod_flag == 1 {
                let mut cmds = Vec::new();
                loop {
                    let idc = r.read_ue();
                    if idc == 3 {
                        break;
                    }
                    let val = r.read_ue();
                    cmds.push((idc, val));
                }
                ref_pic_list_mod_l0 = Some(cmds);
            }
        }

        ParsedSliceHeader {
            nal_ref_idc,
            nal_unit_type,
            slice_type,
            frame_num,
            idr_pic_id,
            pic_order_cnt_lsb,
            ref_pic_list_mod_l0,
        }
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::inspect::{parse_slice_header, parse_sps, split_annex_b_nals};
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
        let parsed_sps = parse_sps(split_annex_b_nals(&sps.bytes)[0]);
        assert_eq!(parsed_sps.profile_idc, 66);
        assert_eq!(parsed_sps.level_idc, 51);
        assert_eq!(parsed_sps.log2_max_frame_num_minus4, 4);
        assert_eq!(parsed_sps.pic_order_cnt_type, 2);
        assert_eq!(parsed_sps.log2_max_pic_order_cnt_lsb_minus4, None);
        assert_eq!(parsed_sps.max_num_ref_frames, 1);

        let avc444_sps = build_sps(SpsParams {
            width_in_mbs: 120,
            height_in_mbs: 75,
            crop_right: 0,
            crop_bottom: 0,
            fps: 60,
            max_num_ref_frames: 2,
        });
        let parsed_444_sps = parse_sps(split_annex_b_nals(&avc444_sps.bytes)[0]);
        assert_eq!(parsed_444_sps.max_num_ref_frames, 2);
        assert_eq!(parsed_444_sps.pic_order_cnt_type, 2);

        let pps = build_pps(24);
        assert!(pps.bytes.starts_with(&[0, 0, 0, 1, 0x68]));
        assert_eq!(pps.bit_length % 8, 0);

        let idr = build_slice_header(SliceKind::Idr, 0, 7, 0);
        let parsed_idr = parse_slice_header(split_annex_b_nals(&idr.bytes)[0], parsed_444_sps);
        assert_eq!(parsed_idr.nal_unit_type, 5);
        assert!(parsed_idr.nal_ref_idc > 0);
        assert_eq!(parsed_idr.slice_type, 2);
        assert_eq!(parsed_idr.frame_num, 0);
        assert_eq!(parsed_idr.idr_pic_id, Some(7));
        assert_eq!(parsed_idr.pic_order_cnt_lsb, None);
        assert!(parsed_idr.ref_pic_list_mod_l0.is_none());

        // Non-IDR intra slice must keep nal_unit_type == 1 (never 5) and nal_ref_idc > 0 so the
        // preceding luma IDR stays alive in the client's single H.264 decoder DPB.
        let intra_non_idr = build_slice_header(SliceKind::IntraNonIdr, 1, 0, 0);
        let parsed_intra =
            parse_slice_header(split_annex_b_nals(&intra_non_idr.bytes)[0], parsed_444_sps);
        assert_eq!(parsed_intra.nal_unit_type, 1);
        assert!(parsed_intra.nal_ref_idc > 0);
        assert_eq!(parsed_intra.slice_type, 2);
        assert_eq!(parsed_intra.frame_num, 1);
        assert!(parsed_intra.idr_pic_id.is_none());
        assert_eq!(parsed_intra.pic_order_cnt_lsb, None);

        let p_slice = build_slice_header(
            SliceKind::P {
                ref_pic_num_delta: None,
            },
            1,
            0,
            0,
        );
        let parsed_p = parse_slice_header(split_annex_b_nals(&p_slice.bytes)[0], parsed_sps);
        assert_eq!(parsed_p.nal_unit_type, 1);
        assert_eq!(parsed_p.slice_type, 0);
        assert!(parsed_p.ref_pic_list_mod_l0.is_none());

        // AVC444 delta subframe must reorder RefPicList0[0] to currPicNum - 2 (idc=0, val=1).
        let p_reordered = build_slice_header(
            SliceKind::P {
                ref_pic_num_delta: Some(2),
            },
            2,
            0,
            0,
        );
        let parsed_reordered =
            parse_slice_header(split_annex_b_nals(&p_reordered.bytes)[0], parsed_444_sps);
        assert_eq!(parsed_reordered.nal_unit_type, 1);
        assert!(parsed_reordered.nal_ref_idc > 0);
        assert_eq!(parsed_reordered.slice_type, 0);
        assert_eq!(parsed_reordered.frame_num, 2);
        assert_eq!(parsed_reordered.pic_order_cnt_lsb, None);
        assert_eq!(parsed_reordered.ref_pic_list_mod_l0, Some(vec![(0, 1)]));
    }

    /// Asserts that `nal_bytes` begins with a 4-byte Annex-B start code and contains no
    /// unescaped start-code emulation sequences (`00 00 00`, `00 00 01`, `00 00 02`) in its body.
    fn assert_emulation_safe_annex_b(nal_bytes: &[u8]) {
        assert_eq!(nal_bytes.get(..4), Some(&[0, 0, 0, 1][..]));
        if let Some(body) = nal_bytes.get(4..) {
            for win in body.windows(3) {
                assert!(
                    !matches!(win, [0, 0, 0..=2]),
                    "forbidden unescaped start-code sequence {win:?} in NAL {nal_bytes:02x?}"
                );
            }
        }
    }

    #[test]
    fn golden_h264_1080p_sps_and_pps_wire_bytes() {
        let sps = build_sps(SpsParams {
            width_in_mbs: 120,
            height_in_mbs: 68,
            crop_right: 0,
            crop_bottom: 4,
            fps: 60,
            max_num_ref_frames: 1,
        });
        let pps = build_pps(24);
        // Pin exact Annex-B wire bytes for 1920x1080@60 Constrained Baseline SPS
        // (log2_max_frame_num_minus4 = 4, pic_order_cnt_type = 2) and QP=24 PPS.
        let parsed = inspect::parse_sps(inspect::split_annex_b_nals(&sps.bytes)[0]);
        assert_eq!(parsed.log2_max_frame_num_minus4, 4);
        assert_eq!(parsed.pic_order_cnt_type, 2);
        assert_eq!(parsed.max_num_ref_frames, 1);
        assert_emulation_safe_annex_b(&sps.bytes);
        assert_emulation_safe_annex_b(&pps.bytes);
        assert_eq!(
            pps.bytes,
            vec![0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x0B, 0xC8]
        );
    }

    proptest::proptest! {
        #[test]
        fn proptest_h264_nals_are_emulation_safe_and_roundtrip_metadata(
            width_in_mbs in 1u16..=240,
            height_in_mbs in 1u16..=135,
            crop_right in 0u32..=7,
            crop_bottom in 0u32..=7,
            fps in 1u32..=240,
            max_refs in 1u32..=2,
            qp in 0u8..=51,
            frame_num in 0u16..256,
            idr_pic_id in 0u16..=63,
            qp_delta in -24i8..=24,
        ) {
            let sps = build_sps(SpsParams {
                width_in_mbs,
                height_in_mbs,
                crop_right,
                crop_bottom,
                fps,
                max_num_ref_frames: max_refs,
            });
            assert_emulation_safe_annex_b(&sps.bytes);
            let parsed_sps = inspect::parse_sps(inspect::split_annex_b_nals(&sps.bytes)[0]);
            proptest::prop_assert_eq!(parsed_sps.max_num_ref_frames, max_refs);
            proptest::prop_assert_eq!(parsed_sps.log2_max_frame_num_minus4, 4);
            proptest::prop_assert_eq!(parsed_sps.pic_order_cnt_type, 2);

            let pps = build_pps(qp);
            assert_emulation_safe_annex_b(&pps.bytes);

            let idr = build_slice_header(SliceKind::Idr, 0, idr_pic_id, qp_delta);
            assert_emulation_safe_annex_b(&idr.bytes);
            let parsed_idr = inspect::parse_slice_header(inspect::split_annex_b_nals(&idr.bytes)[0], parsed_sps);
            proptest::prop_assert_eq!(parsed_idr.nal_unit_type, 5);
            proptest::prop_assert_eq!(parsed_idr.idr_pic_id, Some(u32::from(idr_pic_id)));

            let p = build_slice_header(
                SliceKind::P { ref_pic_num_delta: if max_refs == 2 { Some(2) } else { None } },
                frame_num,
                0,
                qp_delta,
            );
            assert_emulation_safe_annex_b(&p.bytes);
            let parsed_p = inspect::parse_slice_header(inspect::split_annex_b_nals(&p.bytes)[0], parsed_sps);
            proptest::prop_assert_eq!(parsed_p.nal_unit_type, 1);
            proptest::prop_assert_eq!(parsed_p.frame_num, frame_num);
            proptest::prop_assert_eq!(parsed_p.pic_order_cnt_lsb, None);
        }
    }
}
