// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Hardware HEVC (H.265 Main Profile) encoder backed by Linux VA-API (`libva`).
//!
//! Uses `VAProfileHEVCMain` + `VAEntrypointEncSlice` with single-reference low-delay
//! IPPP coding (`delta_poc = -1`), full-range BT.709 VUI, and packed VPS/SPS/PPS/Slice
//! Annex-B headers so the output bitstream can be wrapped directly in
//! `RDPGFX_HEVC_BITMAP_STREAM` (`RDPGFX_CODECID_HEVC420`).

use std::ffi::c_int;
use std::mem::zeroed;

use crate::bitstream::PackedNal;
use crate::ffi::VaLib;
use crate::ffi::sys::{
    VA_ATTRIB_NOT_SUPPORTED, VA_ENC_PACKED_HEADER_PICTURE, VA_ENC_PACKED_HEADER_SEQUENCE,
    VA_ENC_PACKED_HEADER_SLICE, VA_INVALID_SURFACE, VA_PICTURE_HEVC_INVALID,
    VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE, VABufferID, VAConfigAttrib,
    VAConfigAttribEncHEVCBlockSizes, VAConfigAttribValEncHEVCBlockSizes, VAConfigID, VAContextID,
    VADisplay, VAEncPictureParameterBufferHEVC, VAEncPictureParameterBufferType,
    VAEncSequenceParameterBufferHEVC, VAEncSequenceParameterBufferType,
    VAEncSliceParameterBufferHEVC, VAEncSliceParameterBufferType, VAEntrypointEncSlice, VAImage,
    VAPictureHEVC, VAProfileHEVCMain, VASurfaceID,
};
use crate::hevc_bitstream::{
    HEVC_LEVEL_5_1, HEVC_PROFILE_MAIN, HEVC_SLICE_TYPE_I, HEVC_SLICE_TYPE_P, HevcSpsParams,
    NAL_IDR_W_RADL, NAL_TRAIL_R, build_hevc_pps, build_hevc_slice_header, build_hevc_sps,
    build_vps,
};
use crate::{
    OpenedVaDevice, SURFACE_COUNT, VaapiEncoderConfig, VaapiEncoderInfo, VaapiRateControl,
    allocate_va_resources, candidate_drm_devices, check_va, create_buffer_from_ref,
    create_misc_framerate_buffer, create_misc_rate_control_buffer, push_packed_header,
    read_coded_buffer, try_open_device_for_profile, upload_nv12_to_input_surface,
};

/// VA-API packed header type for HEVC VPS / SPS (`VAEncPackedHeaderSequence = 1`).
const PACKED_HDR_HEVC_SEQUENCE: u32 = 1;
/// VA-API packed header type for HEVC PPS (`VAEncPackedHeaderPicture = 2`).
const PACKED_HDR_HEVC_PICTURE: u32 = 2;
/// VA-API packed header type for HEVC Slice (`VAEncPackedHeaderSlice = 3`).
const PACKED_HDR_HEVC_SLICE: u32 = 3;

/// Reconstructed reference picture entry tracked in the 1-ref HEVC DPB.
#[derive(Debug, Clone, Copy)]
struct HevcRefSlot {
    /// VA surface holding the reconstructed reference frame.
    surface: VASurfaceID,
    /// Monotonic full HEVC `PicOrderCntVal` (`0, 1, 2, ...`).
    poc: i32,
}

/// Negotiated HEVC coding/transform block hierarchy queried from the VA-API driver.
#[derive(Debug, Clone, Copy)]
struct HevcBlockSizes {
    /// `log2_min_luma_coding_block_size_minus3` (`0` = 8x8).
    log2_min_cb_minus3: u8,
    /// `log2_diff_max_min_luma_coding_block_size` (`3` = 64x64 CTU when min is 8x8).
    log2_diff_max_min_cb: u8,
    /// `log2_min_luma_transform_block_size_minus2` (`0` = 4x4).
    log2_min_tb_minus2: u8,
    /// `log2_diff_max_min_luma_transform_block_size` (`3` = 32x32 TB when min is 4x4).
    log2_diff_max_min_tb: u8,
    /// `max_transform_hierarchy_depth_inter`.
    max_th_inter: u8,
    /// `max_transform_hierarchy_depth_intra`.
    max_th_intra: u8,
    /// Coding tree unit (CTU) side length in luma samples (`32` or `64`).
    ctu_size: u16,
}

impl Default for HevcBlockSizes {
    fn default() -> Self {
        Self {
            log2_min_cb_minus3: 0,
            log2_diff_max_min_cb: 3,
            log2_min_tb_minus2: 0,
            log2_diff_max_min_tb: 3,
            max_th_inter: 2,
            max_th_intra: 2,
            ctu_size: 64,
        }
    }
}

/// Hardware HEVC (H.265 Main Profile) encoder backed by Linux VA-API (`libva`).
pub struct VaapiHevcEncoder {
    /// Dynamically loaded `libva` and `libva-drm` function table.
    va: VaLib,
    /// Open DRM render node file descriptor.
    drm_fd: c_int,
    /// Initialized `VADisplay` handle.
    display: VADisplay,
    /// Active HEVC Main `VAConfigID`.
    config_id: VAConfigID,
    /// Active HEVC encoding `VAContextID`.
    context_id: VAContextID,
    /// Reusable VA surfaces: `[0]` input NV12 surface, `[1..4]` rotating recon references.
    surfaces: [VASurfaceID; SURFACE_COUNT],
    /// Reusable NV12 staging `VAImage` for uploading frames via `vaPutImage`.
    upload_image: VAImage,
    /// Reusable coded output bitstream `VABufferID`.
    coded_buf: VABufferID,
    /// Visible frame width in pixels.
    width: u16,
    /// Visible frame height in pixels.
    height: u16,
    /// Coded width in luma samples (aligned to 16 pixels).
    aligned_w: u16,
    /// Coded height in luma samples (aligned to 16 pixels).
    aligned_h: u16,
    /// Target frame rate in frames per second.
    fps: u32,
    /// Clamped initial quantization parameter (`18..=40`).
    qp: u8,
    /// Target bitrate in bits per second.
    bitrate_bps: u32,
    /// Active rate control mode negotiated with the driver.
    rate_control: VaapiRateControl,
    /// Bitmask of enabled `VA_ENC_PACKED_HEADER_*` flags supported by the driver.
    packed_headers: u32,
    /// Negotiated CTU/CB/TB block hierarchy.
    block_sizes: HevcBlockSizes,
    /// Prebuilt Annex-B VPS header.
    vps_header: PackedNal,
    /// Prebuilt Annex-B SPS header for the configured geometry.
    sps_header: PackedNal,
    /// Prebuilt Annex-B PPS header for the configured QP.
    pps_header: PackedNal,
    /// Whether at least one IDR frame has been encoded on this instance.
    has_encoded_frame: bool,
    /// Most recent reconstructed reference slot for single-reference IPPP coding.
    last_ref: Option<HevcRefSlot>,
    /// Next reconstructed surface slot index (`0..3`, mapped to `surfaces[1..4]`).
    next_recon_idx: usize,
    /// Device and driver identification metadata.
    info: VaapiEncoderInfo,
}

// SAFETY: All VA-API handles (`VADisplay`, `VAContextID`, `VASurfaceID`, `drm_fd`) are
// exclusively owned by this `VaapiHevcEncoder` instance and never aliased across threads.
unsafe impl Send for VaapiHevcEncoder {}

impl VaapiHevcEncoder {
    /// Opens a DRM render node with VA-API HEVC Main encoding support and allocates all
    /// surfaces, staging images, and buffers for `config`.
    ///
    /// Honours `FERRDP_VAAPI_DEVICE` when set; otherwise probes `/dev/dri/renderD128..135`.
    ///
    /// # Errors
    ///
    /// Returns an error description if `libva` cannot be loaded, no DRM device exposes
    /// `VAProfileHEVCMain` + `VAEntrypointEncSlice`, or VA-API resource creation fails.
    pub fn new(config: VaapiEncoderConfig) -> Result<Self, String> {
        if config.width < 64
            || config.height < 64
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(format!(
                "VA-API HEVC requires even dimensions >= 64x64, got {}x{}",
                config.width, config.height
            ));
        }

        let va = VaLib::load()?;
        let candidates = candidate_drm_devices();
        let mut errors = Vec::new();
        for path in candidates {
            match try_open_device_for_profile(&va, &path, VAProfileHEVCMain, config.rate_control) {
                Ok(opened) => {
                    return Self::finish_init(va, opened, config);
                }
                Err(err) => {
                    errors.push(format!("{path}: {err}"));
                }
            }
        }
        Err(format!(
            "no VA-API HEVC encoder device available ({})",
            errors.join("; ")
        ))
    }

    /// Returns metadata describing the active DRM render node and VA-API driver.
    #[must_use]
    pub const fn info(&self) -> &VaapiEncoderInfo {
        &self.info
    }

    /// Encodes one full-range BT.709 NV12 frame (`y_plane` of size `width * height`,
    /// interleaved `uv_plane` of size `width * (height / 2)`) into an Annex-B HEVC bitstream.
    ///
    /// Returns `(annex_b_bytes, is_keyframe)`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the input slices are too short or any VA-API operation fails.
    pub fn encode_nv12_with_qp(
        &mut self,
        y_plane: &[u8],
        uv_plane: &[u8],
        force_keyframe: bool,
        target_qp: Option<u8>,
    ) -> Result<(Vec<u8>, bool), String> {
        let expected_y = usize::from(self.width).saturating_mul(usize::from(self.height));
        let expected_uv = usize::from(self.width).saturating_mul(usize::from(self.height) / 2);
        if y_plane.len() < expected_y || uv_plane.len() < expected_uv {
            return Err(format!(
                "NV12 buffer too small: got y={} uv={}, expected y>={expected_y} uv>={expected_uv}",
                y_plane.len(),
                uv_plane.len()
            ));
        }

        upload_nv12_to_input_surface(
            &self.va,
            self.display,
            &self.upload_image,
            self.surfaces[0],
            self.width,
            self.height,
            self.aligned_w,
            self.aligned_h,
            y_plane,
            uv_plane,
        )?;

        let is_idr = force_keyframe || !self.has_encoded_frame || self.last_ref.is_none();
        let curr_recon = self.recon_surface(self.next_recon_idx);
        let poc = if is_idr {
            0
        } else {
            self.last_ref.map_or(1, |r| r.poc.wrapping_add(1))
        };
        let active_ref = if is_idr { None } else { self.last_ref };
        let slice_qp_delta = target_qp.map_or(0i8, |qp| {
            let clamped = qp.clamp(18, 42);
            let delta = i16::from(clamped).saturating_sub(i16::from(self.qp));
            i8::try_from(delta.clamp(-24, 24)).unwrap_or(0)
        });

        self.submit_frame(is_idr, curr_recon, active_ref, poc, slice_qp_delta)?;
        let bitstream = read_coded_buffer(&self.va, self.display, self.coded_buf)?;

        self.has_encoded_frame = true;
        self.last_ref = Some(HevcRefSlot {
            surface: curr_recon,
            poc,
        });
        self.next_recon_idx = self.next_recon_idx.saturating_add(1) % 3;

        Ok((bitstream, is_idr))
    }

    /// Allocates VA resources, queries driver HEVC block sizes, and prebuilds VPS/SPS/PPS.
    fn finish_init(
        va: VaLib,
        dev: OpenedVaDevice,
        config: VaapiEncoderConfig,
    ) -> Result<Self, String> {
        let block_sizes = query_hevc_block_sizes(&va, dev.display);
        let aligned_w = config.width.div_ceil(16).saturating_mul(16);
        let aligned_h = config.height.div_ceil(16).saturating_mul(16);
        let qp = config.qp.clamp(18, 40);

        let resources =
            match allocate_va_resources(&va, &dev, VAProfileHEVCMain, aligned_w, aligned_h) {
                Ok(res) => res,
                Err(err) => {
                    dev.cleanup(&va);
                    return Err(err);
                }
            };

        let crop_right = u32::from(aligned_w.saturating_sub(config.width)) / 2;
        let crop_bottom = u32::from(aligned_h.saturating_sub(config.height)) / 2;
        let fps = config.fps.max(1);
        let cu_qp_delta_enabled = dev.rate_control == VaapiRateControl::Vbr;

        let vps_header = build_vps(fps);
        let sps_header = build_hevc_sps(HevcSpsParams {
            coded_width: aligned_w,
            coded_height: aligned_h,
            crop_right,
            crop_bottom,
            fps,
            log2_min_cb_minus3: block_sizes.log2_min_cb_minus3,
            log2_diff_max_min_cb: block_sizes.log2_diff_max_min_cb,
            log2_min_tb_minus2: block_sizes.log2_min_tb_minus2,
            log2_diff_max_min_tb: block_sizes.log2_diff_max_min_tb,
            max_transform_hierarchy_depth_inter: block_sizes.max_th_inter,
            max_transform_hierarchy_depth_intra: block_sizes.max_th_intra,
        });
        let pps_header = build_hevc_pps(qp, cu_qp_delta_enabled);

        Ok(Self {
            va,
            drm_fd: dev.drm_fd,
            display: dev.display,
            config_id: resources.config_id,
            context_id: resources.context_id,
            surfaces: resources.surfaces,
            upload_image: resources.upload_image,
            coded_buf: resources.coded_buf,
            width: config.width,
            height: config.height,
            aligned_w,
            aligned_h,
            fps,
            qp,
            bitrate_bps: config.bitrate_bps.max(500_000),
            rate_control: dev.rate_control,
            packed_headers: dev.packed_headers,
            block_sizes,
            vps_header,
            sps_header,
            pps_header,
            has_encoded_frame: false,
            last_ref: None,
            next_recon_idx: 0,
            info: VaapiEncoderInfo {
                device_path: dev.device_path,
                vendor: dev.vendor,
                rate_control: dev.rate_control,
            },
        })
    }

    /// Returns the reconstructed surface ID for reference slot `0`, `1`, or `2`.
    const fn recon_surface(&self, slot: usize) -> VASurfaceID {
        match slot {
            0 => self.surfaces[1],
            1 => self.surfaces[2],
            _ => self.surfaces[3],
        }
    }

    /// Submits HEVC parameter + packed header buffers for one frame and waits for completion.
    fn submit_frame(
        &self,
        is_idr: bool,
        curr_recon: VASurfaceID,
        active_ref: Option<HevcRefSlot>,
        poc: i32,
        slice_qp_delta: i8,
    ) -> Result<(), String> {
        let mut temp_buffers: Vec<VABufferID> = Vec::with_capacity(14);
        let submit_result = (|| -> Result<(), String> {
            // SAFETY: valid display, context, and input surface IDs.
            check_va(
                &self.va,
                unsafe { (self.va.begin_picture)(self.display, self.context_id, self.surfaces[0]) },
                "vaBeginPicture(HEVC)",
            )?;

            if is_idr {
                self.push_idr_sequence_buffers(&mut temp_buffers)?;
            }

            let mut pic = self.build_pic_param(is_idr, curr_recon, active_ref, poc);
            temp_buffers.push(create_buffer_from_ref(
                &self.va,
                self.display,
                self.context_id,
                VAEncPictureParameterBufferType,
                &mut pic,
            )?);

            if (self.packed_headers & VA_ENC_PACKED_HEADER_SLICE) != 0 {
                let poc_lsb = u8::try_from(poc & 0xFF).unwrap_or(0);
                let slice_hdr = build_hevc_slice_header(is_idr, poc_lsb, slice_qp_delta);
                push_packed_header(
                    &self.va,
                    self.display,
                    self.context_id,
                    &mut temp_buffers,
                    PACKED_HDR_HEVC_SLICE,
                    &slice_hdr,
                )?;
            }

            let mut slice_param = self.build_slice_param(is_idr, active_ref, slice_qp_delta);
            temp_buffers.push(create_buffer_from_ref(
                &self.va,
                self.display,
                self.context_id,
                VAEncSliceParameterBufferType,
                &mut slice_param,
            )?);

            let num_bufs = c_int::try_from(temp_buffers.len())
                .map_err(|_| "HEVC buffer list length overflow".to_owned())?;
            // SAFETY: `temp_buffers` contains valid `VABufferID`s created for `context_id`.
            check_va(
                &self.va,
                unsafe {
                    (self.va.render_picture)(
                        self.display,
                        self.context_id,
                        temp_buffers.as_mut_ptr(),
                        num_bufs,
                    )
                },
                "vaRenderPicture(HEVC)",
            )?;

            // SAFETY: matches preceding `vaBeginPicture`.
            check_va(
                &self.va,
                unsafe { (self.va.end_picture)(self.display, self.context_id) },
                "vaEndPicture(HEVC)",
            )?;

            // SAFETY: waits for hardware encoding on `surfaces[0]` to finish.
            check_va(
                &self.va,
                unsafe { (self.va.sync_surface)(self.display, self.surfaces[0]) },
                "vaSyncSurface(HEVC)",
            )
        })();

        for buf_id in temp_buffers {
            // SAFETY: every `buf_id` in `temp_buffers` was created by `vaCreateBuffer`.
            unsafe {
                let _ = (self.va.destroy_buffer)(self.display, buf_id);
            }
        }
        submit_result
    }

    /// Creates sequence parameters, optional VBR misc buffers, and packed VPS/SPS/PPS buffers.
    fn push_idr_sequence_buffers(&self, buffers: &mut Vec<VABufferID>) -> Result<(), String> {
        let mut seq = self.build_seq_param();
        buffers.push(create_buffer_from_ref(
            &self.va,
            self.display,
            self.context_id,
            VAEncSequenceParameterBufferType,
            &mut seq,
        )?);

        if self.rate_control == VaapiRateControl::Vbr {
            buffers.push(create_misc_rate_control_buffer(
                &self.va,
                self.display,
                self.context_id,
                self.bitrate_bps,
                self.qp,
            )?);
            buffers.push(create_misc_framerate_buffer(
                &self.va,
                self.display,
                self.context_id,
                self.fps,
            )?);
        }

        if (self.packed_headers & VA_ENC_PACKED_HEADER_SEQUENCE) != 0 {
            push_packed_header(
                &self.va,
                self.display,
                self.context_id,
                buffers,
                PACKED_HDR_HEVC_SEQUENCE,
                &self.vps_header,
            )?;
            push_packed_header(
                &self.va,
                self.display,
                self.context_id,
                buffers,
                PACKED_HDR_HEVC_SEQUENCE,
                &self.sps_header,
            )?;
        }
        if (self.packed_headers & VA_ENC_PACKED_HEADER_PICTURE) != 0 {
            push_packed_header(
                &self.va,
                self.display,
                self.context_id,
                buffers,
                PACKED_HDR_HEVC_PICTURE,
                &self.pps_header,
            )?;
        }
        Ok(())
    }

    /// Builds `VAEncSequenceParameterBufferHEVC` matching [`build_hevc_sps`].
    fn build_seq_param(&self) -> VAEncSequenceParameterBufferHEVC {
        // SAFETY: zero-initializing C POD struct.
        let mut seq: VAEncSequenceParameterBufferHEVC = unsafe { zeroed() };
        seq.general_profile_idc = HEVC_PROFILE_MAIN;
        seq.general_level_idc = HEVC_LEVEL_5_1;
        seq.general_tier_flag = 0;
        seq.intra_period = 0;
        seq.intra_idr_period = 0;
        seq.ip_period = 1;
        seq.bits_per_second = self.bitrate_bps;
        seq.pic_width_in_luma_samples = self.aligned_w;
        seq.pic_height_in_luma_samples = self.aligned_h;

        // SAFETY: writing bitfield union inside POD struct.
        unsafe {
            seq.seq_fields.bits.set_chroma_format_idc(1);
            seq.seq_fields.bits.set_bit_depth_luma_minus8(0);
            seq.seq_fields.bits.set_bit_depth_chroma_minus8(0);
            seq.seq_fields.bits.set_low_delay_seq(1);
        }

        seq.log2_min_luma_coding_block_size_minus3 = self.block_sizes.log2_min_cb_minus3;
        seq.log2_diff_max_min_luma_coding_block_size = self.block_sizes.log2_diff_max_min_cb;
        seq.log2_min_transform_block_size_minus2 = self.block_sizes.log2_min_tb_minus2;
        seq.log2_diff_max_min_transform_block_size = self.block_sizes.log2_diff_max_min_tb;
        seq.max_transform_hierarchy_depth_inter = self.block_sizes.max_th_inter;
        seq.max_transform_hierarchy_depth_intra = self.block_sizes.max_th_intra;

        seq.vui_parameters_present_flag = 1;
        // SAFETY: writing VUI bitfield union inside POD struct.
        unsafe {
            seq.vui_fields.bits.set_vui_timing_info_present_flag(1);
            seq.vui_fields.bits.set_bitstream_restriction_flag(1);
            seq.vui_fields
                .bits
                .set_motion_vectors_over_pic_boundaries_flag(1);
            seq.vui_fields.bits.set_restricted_ref_pic_lists_flag(1);
            seq.vui_fields.bits.set_log2_max_mv_length_horizontal(15);
            seq.vui_fields.bits.set_log2_max_mv_length_vertical(15);
        }
        seq.vui_num_units_in_tick = 1;
        seq.vui_time_scale = self.fps;
        seq
    }

    /// Builds `VAEncPictureParameterBufferHEVC` for an IDR or P frame.
    fn build_pic_param(
        &self,
        is_idr: bool,
        curr_recon: VASurfaceID,
        active_ref: Option<HevcRefSlot>,
        poc: i32,
    ) -> VAEncPictureParameterBufferHEVC {
        // SAFETY: zero-initializing C POD struct.
        let mut pic: VAEncPictureParameterBufferHEVC = unsafe { zeroed() };
        pic.decoded_curr_pic = VAPictureHEVC {
            picture_id: curr_recon,
            pic_order_cnt: poc,
            flags: 0,
            va_reserved: [0; 4],
        };
        for slot in &mut pic.reference_frames {
            *slot = invalid_va_pic_hevc();
        }
        if let Some(ref_slot) = active_ref {
            pic.reference_frames[0] = VAPictureHEVC {
                picture_id: ref_slot.surface,
                pic_order_cnt: ref_slot.poc,
                flags: VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                va_reserved: [0; 4],
            };
        }
        pic.coded_buf = self.coded_buf;
        pic.collocated_ref_pic_index = 0xFF;
        pic.last_picture = 0;
        pic.pic_init_qp = self.qp;
        pic.num_ref_idx_l0_default_active_minus1 = 0;
        pic.num_ref_idx_l1_default_active_minus1 = 0;
        pic.slice_pic_parameter_set_id = 0;
        pic.nal_unit_type = if is_idr { NAL_IDR_W_RADL } else { NAL_TRAIL_R };

        // SAFETY: writing picture bitfield union inside POD struct.
        unsafe {
            pic.pic_fields.bits.set_idr_pic_flag(u32::from(is_idr));
            pic.pic_fields
                .bits
                .set_coding_type(if is_idr { 1 } else { 2 });
            pic.pic_fields.bits.set_reference_pic_flag(1);
            pic.pic_fields.bits.set_cu_qp_delta_enabled_flag(u32::from(
                self.rate_control == VaapiRateControl::Vbr,
            ));
            pic.pic_fields
                .bits
                .set_pps_loop_filter_across_slices_enabled_flag(1);
        }
        pic
    }

    /// Builds `VAEncSliceParameterBufferHEVC` covering the entire picture in one slice.
    fn build_slice_param(
        &self,
        is_idr: bool,
        active_ref: Option<HevcRefSlot>,
        slice_qp_delta: i8,
    ) -> VAEncSliceParameterBufferHEVC {
        // SAFETY: zero-initializing C POD struct.
        let mut slice_param: VAEncSliceParameterBufferHEVC = unsafe { zeroed() };
        let ctu = self.block_sizes.ctu_size.max(16);
        let width_in_ctus = u32::from(self.aligned_w.div_ceil(ctu));
        let height_in_ctus = u32::from(self.aligned_h.div_ceil(ctu));
        slice_param.slice_segment_address = 0;
        slice_param.num_ctu_in_slice = width_in_ctus.saturating_mul(height_in_ctus);
        slice_param.slice_type = if is_idr {
            HEVC_SLICE_TYPE_I
        } else {
            HEVC_SLICE_TYPE_P
        };
        slice_param.slice_pic_parameter_set_id = 0;
        slice_param.num_ref_idx_l0_active_minus1 = 0;
        slice_param.num_ref_idx_l1_active_minus1 = 0;

        for slot in &mut slice_param.ref_pic_list0 {
            *slot = invalid_va_pic_hevc();
        }
        for slot in &mut slice_param.ref_pic_list1 {
            *slot = invalid_va_pic_hevc();
        }
        if !is_idr && let Some(ref_slot) = active_ref {
            slice_param.ref_pic_list0[0] = VAPictureHEVC {
                picture_id: ref_slot.surface,
                pic_order_cnt: ref_slot.poc,
                flags: VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                va_reserved: [0; 4],
            };
        }

        slice_param.max_num_merge_cand = 5;
        slice_param.slice_qp_delta = slice_qp_delta;
        // SAFETY: writing slice bitfield union inside POD struct.
        unsafe {
            slice_param.slice_fields.bits.set_last_slice_of_pic_flag(1);
            slice_param
                .slice_fields
                .bits
                .set_slice_loop_filter_across_slices_enabled_flag(1);
        }
        slice_param
    }
}

impl Drop for VaapiHevcEncoder {
    fn drop(&mut self) {
        let num_surfaces = c_int::try_from(SURFACE_COUNT).unwrap_or(4);
        // SAFETY: all handles are owned by `self` and destroyed in reverse creation order.
        unsafe {
            let _ = (self.va.destroy_buffer)(self.display, self.coded_buf);
            let _ = (self.va.destroy_image)(self.display, self.upload_image.image_id);
            let _ = (self.va.destroy_context)(self.display, self.context_id);
            let _ =
                (self.va.destroy_surfaces)(self.display, self.surfaces.as_mut_ptr(), num_surfaces);
            let _ = (self.va.destroy_config)(self.display, self.config_id);
            let _ = (self.va.terminate)(self.display);
            libc::close(self.drm_fd);
        }
    }
}

/// Returns an invalid `VAPictureHEVC` sentinel entry for unused DPB/ref-list slots.
const fn invalid_va_pic_hevc() -> VAPictureHEVC {
    VAPictureHEVC {
        picture_id: VA_INVALID_SURFACE,
        pic_order_cnt: 0,
        flags: VA_PICTURE_HEVC_INVALID,
        va_reserved: [0; 4],
    }
}

/// Queries driver-supported HEVC CTU/CB/TB sizes, falling back to widely supported 64x64 CTU defaults.
fn query_hevc_block_sizes(va: &VaLib, display: VADisplay) -> HevcBlockSizes {
    let mut attrib = VAConfigAttrib {
        type_: VAConfigAttribEncHEVCBlockSizes,
        value: 0,
    };
    // SAFETY: `display` is initialized and `attrib` points to 1 element.
    let status = unsafe {
        (va.get_config_attributes)(
            display,
            VAProfileHEVCMain,
            VAEntrypointEncSlice,
            &raw mut attrib,
            1,
        )
    };
    if status != 0 || attrib.value == VA_ATTRIB_NOT_SUPPORTED || attrib.value == 0 {
        return HevcBlockSizes::default();
    }

    let val = VAConfigAttribValEncHEVCBlockSizes {
        value: attrib.value,
    };
    // SAFETY: reading bitfields from initialized union.
    let (max_ctb_m3, min_coding_m3, max_transform_m2, min_transform_m2, max_th_inter, max_th_intra) = unsafe {
        (
            u8::try_from(val.bits.log2_max_coding_tree_block_size_minus3()).unwrap_or(3),
            u8::try_from(val.bits.log2_min_luma_coding_block_size_minus3()).unwrap_or(0),
            u8::try_from(val.bits.log2_max_luma_transform_block_size_minus2()).unwrap_or(3),
            u8::try_from(val.bits.log2_min_luma_transform_block_size_minus2()).unwrap_or(0),
            u8::try_from(val.bits.max_max_transform_hierarchy_depth_inter()).unwrap_or(2),
            u8::try_from(val.bits.max_max_transform_hierarchy_depth_intra()).unwrap_or(2),
        )
    };
    let ctb_log2 = max_ctb_m3.saturating_add(3).clamp(4, 6);
    let min_coding_log2 = min_coding_m3.saturating_add(3).min(ctb_log2);
    let max_transform_log2 = max_transform_m2.saturating_add(2).clamp(2, 5).min(ctb_log2);
    let min_transform_log2 = min_transform_m2.saturating_add(2).min(max_transform_log2);

    HevcBlockSizes {
        log2_min_cb_minus3: min_coding_log2.saturating_sub(3),
        log2_diff_max_min_cb: ctb_log2.saturating_sub(min_coding_log2),
        log2_min_tb_minus2: min_transform_log2.saturating_sub(2),
        log2_diff_max_min_tb: max_transform_log2.saturating_sub(min_transform_log2),
        max_th_inter: max_th_inter.min(2),
        max_th_intra: max_th_intra.min(2),
        ctu_size: 1u16 << ctb_log2,
    }
}
