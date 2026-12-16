// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Minimal isolated VA-API hardware H.264 Constrained Baseline encoder for `ferrdp`.
//!
//! Dynamically loads `libva.so.2` and `libva-drm.so.2` at runtime via `dlopen` so the
//! main `ferrdp` binary can stay `#![forbid(unsafe_code)]` and still run cleanly on
//! hosts without VA-API drivers or libraries installed.

#![allow(unsafe_code)]

mod bitstream;
mod ffi;
mod hevc;
mod hevc_bitstream;

pub use hevc::VaapiHevcEncoder;

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::mem::{size_of, zeroed};
use std::ptr::{copy_nonoverlapping, null_mut};
use std::slice;

use bitstream::{PackedNal, SliceKind, SpsParams, build_pps, build_slice_header, build_sps};
use ffi::VaLib;
use ffi::sys::{
    VA_CODED_BUF_STATUS_BAD_BITSTREAM, VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW,
    VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK, VA_ENC_PACKED_HEADER_PICTURE,
    VA_ENC_PACKED_HEADER_SEQUENCE, VA_ENC_PACKED_HEADER_SLICE, VA_INVALID_ID, VA_INVALID_SURFACE,
    VA_PICTURE_H264_INVALID, VA_PICTURE_H264_SHORT_TERM_REFERENCE, VA_PROGRESSIVE, VA_RC_CQP,
    VA_RC_VBR, VA_RT_FORMAT_YUV420, VA_SURFACE_ATTRIB_SETTABLE, VABufferID, VACodedBufferSegment,
    VAConfigAttrib, VAConfigAttribEncPackedHeaders, VAConfigAttribRTFormat,
    VAConfigAttribRateControl, VAConfigID, VAContextID, VADisplay, VAEncCodedBufferType,
    VAEncMiscParameterBuffer, VAEncMiscParameterBufferType, VAEncMiscParameterFrameRate,
    VAEncMiscParameterRateControl, VAEncMiscParameterTypeFrameRate,
    VAEncMiscParameterTypeRateControl, VAEncPackedHeaderDataBufferType, VAEncPackedHeaderH264_PPS,
    VAEncPackedHeaderH264_SPS, VAEncPackedHeaderH264_Slice, VAEncPackedHeaderParameterBuffer,
    VAEncPackedHeaderParameterBufferType, VAEncPictureParameterBufferH264,
    VAEncPictureParameterBufferType, VAEncSequenceParameterBufferH264,
    VAEncSequenceParameterBufferType, VAEncSliceParameterBufferH264, VAEncSliceParameterBufferType,
    VAEntrypoint, VAEntrypointEncSlice, VAGenericValueTypeInteger, VAImage, VAImageFormat,
    VAPictureH264, VAProfile, VAProfileH264ConstrainedBaseline, VAStatus, VASurfaceAttrib,
    VASurfaceAttribPixelFormat, VASurfaceID,
};

/// `VA_STATUS_SUCCESS` typed as `VAStatus` (`i32`).
const STATUS_SUCCESS: VAStatus = 0;

/// `FourCC` code for semi-planar 4:2:0 NV12 (`'N' | 'V'<<8 | '1'<<16 | '2'<<24`).
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");

/// Rate-control strategy used by [`VaapiH264Encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaapiRateControl {
    /// Constant Quantization Parameter (crisp consistent desktop text, zero VBR ramp-up).
    Cqp,
    /// Variable Bitrate targeting `bitrate_bps` with `qp` as initial QP.
    Vbr,
}

/// Configuration for creating a [`VaapiH264Encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaapiEncoderConfig {
    /// Visible picture width in pixels (must be even and `>= 16`).
    pub width: u16,
    /// Visible picture height in pixels (must be even and `>= 16`).
    pub height: u16,
    /// Target frame rate in frames per second (used for VUI timing and VBR).
    pub fps: u32,
    /// Target quantization parameter (`18..=40`, lower means sharper).
    pub qp: u8,
    /// Target bitrate in bits per second (used when `rate_control == VaapiRateControl::Vbr`).
    pub bitrate_bps: u32,
    /// Rate control mode (`Cqp` or `Vbr`).
    pub rate_control: VaapiRateControl,
}

/// Metadata about the active VA-API hardware encoder backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaapiEncoderInfo {
    /// Opened DRM render node path (e.g. `/dev/dri/renderD128`).
    pub device_path: String,
    /// Vendor/driver string reported by `vaQueryVendorString`.
    pub vendor: String,
    /// Selected rate control mode.
    pub rate_control: VaapiRateControl,
}

/// Silent `libva` message callback preventing `libva info:` output on stderr.
const unsafe extern "C" fn silent_va_callback(_user_context: *mut c_void, _message: *const c_char) {
}

/// Total number of VA surfaces allocated per encoder (`1` input + `3` reconstructed DPB slots).
pub(crate) const SURFACE_COUNT: usize = 4;

/// Reconstructed reference picture entry tracked in the sliding-window H.264 DPB.
#[derive(Debug, Clone, Copy)]
struct RefSlot {
    /// VA surface holding the reconstructed reference frame.
    surface: VASurfaceID,
    /// H.264 `frame_num` modulo 16.
    frame_num: u16,
    /// Monotonic full H.264 `PicOrderCnt`.
    poc: i32,
}

/// Shared RAII owner of an opened VA-API device, encoding context, surfaces, staging image,
/// and coded bitstream buffer used by both H.264 and HEVC encoders.
pub(crate) struct VaapiSession {
    /// Dynamically loaded `libva` and `libva-drm` function table.
    pub(crate) va: VaLib,
    /// Open DRM render node file descriptor.
    drm_fd: c_int,
    /// Initialized `VADisplay` handle.
    pub(crate) display: VADisplay,
    /// Active profile `VAConfigID`.
    config_id: VAConfigID,
    /// Active encoding `VAContextID`.
    context_id: VAContextID,
    /// Reusable VA surfaces: `[0]` input NV12 surface, `[1..4]` rotating recon references.
    surfaces: [VASurfaceID; SURFACE_COUNT],
    /// Reusable NV12 staging `VAImage` for uploading frames via `vaPutImage`.
    upload_image: VAImage,
    /// Reusable coded output bitstream `VABufferID`.
    pub(crate) coded_buf: VABufferID,
    /// Visible frame width in pixels.
    pub(crate) width: u16,
    /// Visible frame height in pixels.
    pub(crate) height: u16,
    /// Macroblock-aligned coded width in pixels.
    pub(crate) aligned_w: u16,
    /// Macroblock-aligned coded height in pixels.
    pub(crate) aligned_h: u16,
    /// Target frame rate in frames per second (`>= 1`).
    pub(crate) fps: u32,
    /// Clamped initial quantization parameter (`18..=40`).
    pub(crate) qp: u8,
    /// Target bitrate in bits per second (`>= 500_000`).
    pub(crate) bitrate_bps: u32,
    /// Active rate control mode negotiated with the driver.
    pub(crate) rate_control: VaapiRateControl,
    /// Bitmask of enabled `VA_ENC_PACKED_HEADER_*` flags supported by the driver.
    pub(crate) packed_headers: u32,
    /// Device and driver identification metadata.
    pub(crate) info: VaapiEncoderInfo,
}

// SAFETY: All VA-API handles (`VADisplay`, `VAContextID`, `VASurfaceID`, `drm_fd`) are
// exclusively owned by this `VaapiSession` instance and never aliased across threads.
unsafe impl Send for VaapiSession {}

impl VaapiSession {
    /// Validates `config` dimensions, probes DRM render nodes for `profile`, and allocates
    /// all VA-API surfaces, context, upload image, and coded output buffer.
    pub(crate) fn open(
        config: VaapiEncoderConfig,
        profile: VAProfile,
        min_dim: u16,
        codec_label: &str,
    ) -> Result<Self, String> {
        if config.width < min_dim
            || config.height < min_dim
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(format!(
                "VA-API {codec_label} requires even dimensions >= {min_dim}x{min_dim}, got {}x{}",
                config.width, config.height
            ));
        }

        let va = VaLib::load()?;
        let mut errors = Vec::new();
        let mut opened = None;
        for path in candidate_drm_devices() {
            match try_open_device_for_profile(&va, &path, profile, config.rate_control) {
                Ok(dev) => {
                    opened = Some(dev);
                    break;
                }
                Err(err) => errors.push(format!("{path}: {err}")),
            }
        }
        let Some(dev) = opened else {
            return Err(format!(
                "no VA-API {codec_label} encoder device available ({})",
                errors.join("; ")
            ));
        };

        let aligned_w = config.width.div_ceil(16).saturating_mul(16);
        let aligned_h = config.height.div_ceil(16).saturating_mul(16);
        let resources = match allocate_va_resources(&va, &dev, profile, aligned_w, aligned_h) {
            Ok(res) => res,
            Err(err) => {
                dev.cleanup(&va);
                return Err(err);
            }
        };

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
            fps: config.fps.max(1),
            qp: config.qp.clamp(18, 40),
            bitrate_bps: config.bitrate_bps.max(500_000),
            rate_control: dev.rate_control,
            packed_headers: dev.packed_headers,
            info: VaapiEncoderInfo {
                device_path: dev.device_path,
                vendor: dev.vendor,
                rate_control: dev.rate_control,
            },
        })
    }

    /// Returns `(crop_right, crop_bottom)` in 4:2:0 subsampling units (`2`-pixel units).
    pub(crate) fn crop_offsets(&self) -> (u32, u32) {
        (
            u32::from(self.aligned_w.saturating_sub(self.width)) / 2,
            u32::from(self.aligned_h.saturating_sub(self.height)) / 2,
        )
    }

    /// Returns the reconstructed surface ID for reference slot `0`, `1`, or `2`.
    pub(crate) const fn recon_surface(&self, slot: usize) -> VASurfaceID {
        match slot {
            0 => self.surfaces[1],
            1 => self.surfaces[2],
            _ => self.surfaces[3],
        }
    }

    /// Validates NV12 slice sizes and DMAs the frame onto `surfaces[0]`.
    pub(crate) fn validate_and_upload_nv12(
        &self,
        y_plane: &[u8],
        uv_plane: &[u8],
    ) -> Result<(), String> {
        let w = usize::from(self.width);
        let h = usize::from(self.height);
        let expected_y = w.saturating_mul(h);
        let expected_uv = w.saturating_mul(h / 2);
        if y_plane.len() < expected_y || uv_plane.len() < expected_uv {
            return Err(format!(
                "NV12 buffer too small for {}x{}: got y={} uv={}, expected y>={expected_y} uv>={expected_uv}",
                self.width,
                self.height,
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
        )
    }

    /// Reads all segments from `self.coded_buf` into a contiguous Annex-B byte vector.
    pub(crate) fn read_coded_buffer(&self) -> Result<Vec<u8>, String> {
        read_coded_buffer(&self.va, self.display, self.coded_buf)
    }

    /// Creates a VA buffer initialized from a typed struct reference.
    pub(crate) fn create_buffer_from_ref<T>(
        &self,
        buf_type: ffi::sys::VABufferType,
        value: &mut T,
    ) -> Result<VABufferID, String> {
        create_buffer_from_ref(&self.va, self.display, self.context_id, buf_type, value)
    }

    /// Appends packed-header parameter and data VA buffers for `nal` to `buffers`.
    pub(crate) fn push_packed_header(
        &self,
        buffers: &mut Vec<VABufferID>,
        header_type: u32,
        nal: &PackedNal,
    ) -> Result<(), String> {
        push_packed_header(
            &self.va,
            self.display,
            self.context_id,
            buffers,
            header_type,
            nal,
        )
    }

    /// Appends VBR rate-control and frame-rate misc buffers when `rate_control == Vbr`.
    pub(crate) fn push_vbr_misc_buffers(
        &self,
        buffers: &mut Vec<VABufferID>,
    ) -> Result<(), String> {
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
        Ok(())
    }

    /// Runs `vaBeginPicture`, invokes `populate` to build per-frame buffers, submits them via
    /// `vaRenderPicture`, finishes with `vaEndPicture` + `vaSyncSurface`, and always destroys
    /// all temporary VA buffers.
    pub(crate) fn submit_picture(
        &self,
        populate: impl FnOnce(&mut Vec<VABufferID>) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut temp_buffers: Vec<VABufferID> = Vec::with_capacity(14);
        let submit_result = (|| -> Result<(), String> {
            // SAFETY: `display`, `context_id`, and `surfaces[0]` are valid and live.
            check_va(
                &self.va,
                unsafe { (self.va.begin_picture)(self.display, self.context_id, self.surfaces[0]) },
                "vaBeginPicture",
            )?;

            populate(&mut temp_buffers)?;

            let num_bufs = c_int::try_from(temp_buffers.len())
                .map_err(|_| "buffer list length overflow".to_owned())?;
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
                "vaRenderPicture",
            )?;

            // SAFETY: matches preceding `vaBeginPicture`.
            check_va(
                &self.va,
                unsafe { (self.va.end_picture)(self.display, self.context_id) },
                "vaEndPicture",
            )?;

            // SAFETY: waits for hardware encoding on `surfaces[0]` to finish.
            check_va(
                &self.va,
                unsafe { (self.va.sync_surface)(self.display, self.surfaces[0]) },
                "vaSyncSurface",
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
}

impl Drop for VaapiSession {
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

/// Hardware H.264 Constrained Baseline encoder backed by Linux VA-API (`libva`).
pub struct VaapiH264Encoder {
    /// Owned VA-API device, surfaces, context, staging image, and coded buffer.
    session: VaapiSession,
    /// Coded width in 16x16 macroblocks.
    width_in_mbs: u16,
    /// Coded height in 16x16 macroblocks.
    height_in_mbs: u16,
    /// Maximum short-term DPB reference frames (`1` for AVC420, `2` for interleaved AVC444).
    max_ref_frames: u32,
    /// Prebuilt Annex-B SPS header for the configured geometry.
    seq_header: PackedNal,
    /// Prebuilt Annex-B PPS header for the configured QP.
    pic_header: PackedNal,
    /// Whether at least one IDR frame has been encoded on this instance.
    has_encoded_frame: bool,
    /// Sliding-window DPB history: `[0]` most recent reference, `[1]` second most recent.
    ref_history: [Option<RefSlot>; 2],
    /// Next reconstructed surface slot index (`0..3`, mapped to `surfaces[1..4]`).
    next_recon_idx: usize,
    /// `frame_num` of the most recently encoded reference picture (`0..16`).
    last_frame_num: u16,
    /// Monotonic full `PicOrderCnt` of the most recently encoded reference picture (`0, 2, 4, ...`).
    last_poc: i32,
    /// Monotonically incrementing `idr_pic_id` across IDR keyframes.
    next_idr_pic_id: u16,
}

/// Per-frame H.264 reference and picture numbering state passed into VA-API submission.
struct FrameSubmitParams {
    /// Slice kind (`Idr`, `IntraNonIdr`, or `P` with optional `ref_pic_list_modification`).
    kind: SliceKind,
    /// Reconstructed output surface ID for the current frame.
    curr_recon: VASurfaceID,
    /// Active DPB short-term reference slots to declare in `VAEncPictureParameterBufferH264`.
    dpb_refs: [Option<RefSlot>; 2],
    /// Selected L0 prediction reference slot for `RefPicList0[0]` (when `kind` is `P`).
    active_ref: Option<RefSlot>,
    /// H.264 `frame_num` modulo 16.
    frame_num: u16,
    /// Monotonic full H.264 `PicOrderCnt` (`0, 2, 4, ...`), masked `& 0xff` for `pic_order_cnt_lsb`.
    poc: i32,
    /// H.264 `idr_pic_id` (used only when `kind` is `SliceKind::Idr`).
    idr_pic_id: u16,
    /// Per-frame `slice_qp_delta` relative to PPS `pic_init_qp`.
    slice_qp_delta: i8,
}

impl VaapiH264Encoder {
    /// Opens a DRM render node with VA-API H.264 Constrained Baseline encoding support and
    /// allocates all surfaces, staging images, and buffers for `config`.
    ///
    /// Honours the `FERRDP_VAAPI_DEVICE` environment variable when set; otherwise probes
    /// `/dev/dri/renderD128` through `/dev/dri/renderD135`.
    ///
    /// # Errors
    ///
    /// Returns an error description if `libva` cannot be loaded, no DRM device exposes
    /// H.264 Constrained Baseline encoding, or VA-API resource creation fails.
    pub fn new(config: VaapiEncoderConfig) -> Result<Self, String> {
        Self::new_with_max_refs(config, 1)
    }

    /// Opens a DRM render node configured for single-stream interleaved `[MS-RDPEGFX]` AVC444
    /// encoding (`max_num_ref_frames = 2`), where luma and chroma subframes share one H.264
    /// decoder DPB and each P-subframe predicts from its own channel (`frame_num - 2`).
    ///
    /// # Errors
    ///
    /// Returns an error description if `libva` cannot be loaded, no DRM device exposes
    /// H.264 Constrained Baseline encoding, or VA-API resource creation fails.
    pub fn new_avc444(config: VaapiEncoderConfig) -> Result<Self, String> {
        Self::new_with_max_refs(config, 2)
    }

    /// Shared constructor configuring `max_ref_frames` (`1` for AVC420, `2` for AVC444).
    fn new_with_max_refs(config: VaapiEncoderConfig, max_ref_frames: u32) -> Result<Self, String> {
        let session = VaapiSession::open(config, VAProfileH264ConstrainedBaseline, 16, "H.264")?;
        let width_in_mbs = session.aligned_w / 16;
        let height_in_mbs = session.aligned_h / 16;
        let max_ref_frames = max_ref_frames.clamp(1, 2);
        let (crop_right, crop_bottom) = session.crop_offsets();
        let seq_header = build_sps(SpsParams {
            width_in_mbs,
            height_in_mbs,
            crop_right,
            crop_bottom,
            fps: session.fps,
            max_num_ref_frames: max_ref_frames,
        });
        let pic_header = build_pps(session.qp);

        Ok(Self {
            session,
            width_in_mbs,
            height_in_mbs,
            max_ref_frames,
            seq_header,
            pic_header,
            has_encoded_frame: false,
            ref_history: [None, None],
            next_recon_idx: 0,
            last_frame_num: 0,
            last_poc: 0,
            next_idr_pic_id: 0,
        })
    }

    /// Returns metadata describing the active DRM render node and VA-API driver.
    #[must_use]
    pub const fn info(&self) -> &VaapiEncoderInfo {
        &self.session.info
    }

    /// Encodes one full-range BT.709 NV12 frame (`y_plane` of size `width * height`,
    /// interleaved `uv_plane` of size `width * (height / 2)`) into an Annex-B H.264 bitstream.
    ///
    /// # Errors
    ///
    /// Returns an error string if the input slices are too short or any VA-API operation fails.
    pub fn encode_nv12(
        &mut self,
        y_plane: &[u8],
        uv_plane: &[u8],
        force_keyframe: bool,
    ) -> Result<Vec<u8>, String> {
        self.encode_nv12_with_qp(y_plane, uv_plane, force_keyframe, None)
    }

    /// Encodes one NV12 frame with an optional per-frame quantization parameter override (`18..=42`).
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
    ) -> Result<Vec<u8>, String> {
        let kind = if force_keyframe || !self.has_encoded_frame || self.ref_history[0].is_none() {
            SliceKind::Idr
        } else {
            SliceKind::P {
                ref_pic_num_delta: None,
            }
        };
        let active_ref = if matches!(kind, SliceKind::P { .. }) {
            self.ref_history[0]
        } else {
            None
        };
        self.encode_single_frame(y_plane, uv_plane, kind, active_ref, target_qp)
    }

    /// Encodes a synchronized `[MS-RDPEGFX]` AVC444 `(luma, chroma)` subframe pair into a single
    /// shared H.264 bitstream (`max_num_ref_frames = 2`), as required by `[MS-RDPEGFX]` 2.2.4.4.3.
    ///
    /// On keyframes, luma is emitted as an IDR slice (`frame_num = 0`) and chroma as a non-IDR
    /// intra slice (`frame_num = 1`) so luma remains in the decoder DPB. On subsequent delta
    /// frames, both subframes are emitted as P-slices with `ref_pic_list_modification` selecting
    /// `currPicNum - 2` so luma predicts from the previous luma and chroma predicts from the
    /// previous chroma inside the client's single H.264 decoder.
    ///
    /// # Errors
    ///
    /// Returns an error if the encoder was not created via [`Self::new_avc444`], if any plane
    /// slice is smaller than the configured geometry, or if VA-API submission fails.
    pub fn encode_nv12_avc444_pair(
        &mut self,
        luma_y: &[u8],
        luma_uv: &[u8],
        chroma_y: &[u8],
        chroma_uv: &[u8],
        force_keyframe: bool,
        target_qp: Option<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        if self.max_ref_frames < 2 {
            return Err("encode_nv12_avc444_pair requires VaapiH264Encoder::new_avc444".to_owned());
        }

        let is_key_pair = force_keyframe
            || !self.has_encoded_frame
            || self.ref_history[0].is_none()
            || self.ref_history[1].is_none();

        if is_key_pair {
            let luma =
                self.encode_single_frame(luma_y, luma_uv, SliceKind::Idr, None, target_qp)?;
            let chroma = match self.encode_single_frame(
                chroma_y,
                chroma_uv,
                SliceKind::IntraNonIdr,
                None,
                target_qp,
            ) {
                Ok(bytes) => bytes,
                Err(err) => {
                    self.invalidate_dpb();
                    return Err(err);
                }
            };
            Ok((luma, chroma))
        } else {
            // Prior DPB order is [C(k-1), L(k-1)], so ref_history[1] is L(k-1).
            let prev_luma = self.ref_history[1];
            let luma = self.encode_single_frame(
                luma_y,
                luma_uv,
                SliceKind::P {
                    ref_pic_num_delta: Some(2),
                },
                prev_luma,
                target_qp,
            )?;
            // After encoding L(k), DPB order is [L(k), C(k-1)], so ref_history[1] is C(k-1).
            let prev_chroma = self.ref_history[1];
            let chroma = match self.encode_single_frame(
                chroma_y,
                chroma_uv,
                SliceKind::P {
                    ref_pic_num_delta: Some(2),
                },
                prev_chroma,
                target_qp,
            ) {
                Ok(bytes) => bytes,
                Err(err) => {
                    self.invalidate_dpb();
                    return Err(err);
                }
            };
            Ok((luma, chroma))
        }
    }

    /// Resets tracked DPB references so the next encode forces a fresh IDR keyframe pair.
    const fn invalidate_dpb(&mut self) {
        self.has_encoded_frame = false;
        self.ref_history = [None, None];
    }

    /// Uploads one NV12 frame, submits it with `kind` and `active_ref`, and updates the DPB.
    fn encode_single_frame(
        &mut self,
        y_plane: &[u8],
        uv_plane: &[u8],
        kind: SliceKind,
        active_ref: Option<RefSlot>,
        target_qp: Option<u8>,
    ) -> Result<Vec<u8>, String> {
        self.session.validate_and_upload_nv12(y_plane, uv_plane)?;

        let is_idr = matches!(kind, SliceKind::Idr);
        let (frame_num, poc, idr_pic_id) = if is_idr {
            let id = self.next_idr_pic_id;
            self.next_idr_pic_id = self.next_idr_pic_id.wrapping_add(1);
            (0u16, 0i32, id)
        } else {
            let next_poc = self.last_poc.checked_add(2).unwrap_or(0);
            (self.last_frame_num.wrapping_add(1) & 0x0f, next_poc, 0u16)
        };

        let clamped_qp = target_qp.map_or(self.session.qp, |q| q.clamp(18, 42));
        let slice_qp_delta =
            i8::try_from(i16::from(clamped_qp).saturating_sub(i16::from(self.session.qp)))
                .unwrap_or(0);

        let curr_slot = if is_idr { 0 } else { self.next_recon_idx };
        let curr_recon = self.session.recon_surface(curr_slot);
        let dpb_refs = if is_idr {
            [None, None]
        } else {
            self.ref_history
        };
        let params = FrameSubmitParams {
            kind,
            curr_recon,
            dpb_refs,
            active_ref,
            frame_num,
            poc,
            idr_pic_id,
            slice_qp_delta,
        };
        self.submit_and_sync_frame(&params)?;

        let encoded = self.session.read_coded_buffer()?;
        let new_ref = RefSlot {
            surface: curr_recon,
            frame_num,
            poc,
        };
        if is_idr || self.max_ref_frames <= 1 {
            self.ref_history = [Some(new_ref), None];
        } else {
            self.ref_history = [Some(new_ref), self.ref_history[0]];
        }
        self.next_recon_idx = curr_slot.saturating_add(1) % 3;
        self.last_frame_num = frame_num;
        self.last_poc = poc;
        self.has_encoded_frame = true;
        Ok(encoded)
    }

    /// Submits parameter and packed-header buffers for one frame, triggers VA-API encode,
    /// waits for completion, and destroys all temporary per-frame VA buffers.
    fn submit_and_sync_frame(&self, params: &FrameSubmitParams) -> Result<(), String> {
        self.session.submit_picture(|temp_buffers| {
            if matches!(params.kind, SliceKind::Idr) {
                self.push_idr_sequence_buffers(temp_buffers)?;
            }

            let mut pic = self.build_pic_param(params);
            temp_buffers.push(
                self.session
                    .create_buffer_from_ref(VAEncPictureParameterBufferType, &mut pic)?,
            );

            if (self.session.packed_headers & VA_ENC_PACKED_HEADER_SLICE) != 0 {
                let poc_lsb = u16::try_from(params.poc & 0xff).unwrap_or(0);
                let slice_hdr = build_slice_header(
                    params.kind,
                    params.frame_num,
                    params.idr_pic_id,
                    poc_lsb,
                    params.slice_qp_delta,
                );
                self.session.push_packed_header(
                    temp_buffers,
                    VAEncPackedHeaderH264_Slice,
                    &slice_hdr,
                )?;
            }

            let mut slice_param = self.build_slice_param(params);
            temp_buffers.push(
                self.session
                    .create_buffer_from_ref(VAEncSliceParameterBufferType, &mut slice_param)?,
            );
            Ok(())
        })
    }

    /// Creates sequence parameters, optional VBR misc buffers, and packed SPS/PPS buffers
    /// submitted ahead of an IDR keyframe.
    fn push_idr_sequence_buffers(&self, buffers: &mut Vec<VABufferID>) -> Result<(), String> {
        let mut seq = self.build_seq_param();
        buffers.push(
            self.session
                .create_buffer_from_ref(VAEncSequenceParameterBufferType, &mut seq)?,
        );
        self.session.push_vbr_misc_buffers(buffers)?;

        if (self.session.packed_headers & VA_ENC_PACKED_HEADER_SEQUENCE) != 0 {
            self.session.push_packed_header(
                buffers,
                VAEncPackedHeaderH264_SPS,
                &self.seq_header,
            )?;
        }
        if (self.session.packed_headers & VA_ENC_PACKED_HEADER_PICTURE) != 0 {
            self.session.push_packed_header(
                buffers,
                VAEncPackedHeaderH264_PPS,
                &self.pic_header,
            )?;
        }
        Ok(())
    }
}

/// Temporarily holds an initialized DRM + `VADisplay` pair during encoder setup.
pub(crate) struct OpenedVaDevice {
    /// Open DRM file descriptor.
    pub(crate) drm_fd: c_int,
    /// Initialized `VADisplay`.
    pub(crate) display: VADisplay,
    /// Device path string.
    pub(crate) device_path: String,
    /// Driver vendor string.
    pub(crate) vendor: String,
    /// Selected rate control mode.
    pub(crate) rate_control: VaapiRateControl,
    /// Supported packed header mask.
    pub(crate) packed_headers: u32,
}

impl OpenedVaDevice {
    /// Releases `display` and closes `drm_fd` on setup failure.
    pub(crate) fn cleanup(self, va: &VaLib) {
        // SAFETY: `self` owns both `display` and `drm_fd`.
        unsafe {
            let _ = (va.terminate)(self.display);
            libc::close(self.drm_fd);
        }
    }
}

/// Probes one DRM render node for encode support on `profile` + `VAEntrypointEncSlice`.
pub(crate) fn try_open_device_for_profile(
    va: &VaLib,
    path: &str,
    profile: VAProfile,
    preferred_rc: VaapiRateControl,
) -> Result<OpenedVaDevice, String> {
    let c_path = CString::new(path).map_err(|_| "invalid device path".to_owned())?;
    // SAFETY: `c_path` is a valid NUL-terminated path string.
    let drm_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if drm_fd < 0 {
        return Err("cannot open DRM render node".to_owned());
    }

    // SAFETY: `drm_fd` is a valid open file descriptor.
    let display = unsafe { (va.get_display_drm)(drm_fd) };
    if display.is_null() {
        // SAFETY: closing failed fd.
        unsafe {
            libc::close(drm_fd);
        }
        return Err("vaGetDisplayDRM returned null".to_owned());
    }

    if let Some(set_info) = va.set_info_callback {
        // SAFETY: valid display and static extern "C" callback.
        unsafe {
            let _ = set_info(display, Some(silent_va_callback), null_mut());
        }
    }
    if let Some(set_err) = va.set_error_callback {
        // SAFETY: valid display and static extern "C" callback.
        unsafe {
            let _ = set_err(display, Some(silent_va_callback), null_mut());
        }
    }

    let mut major: c_int = 0;
    let mut minor: c_int = 0;
    // SAFETY: `display` is valid; raw pointers target stack variables.
    let init_status = unsafe { (va.initialize)(display, &raw mut major, &raw mut minor) };
    if init_status != STATUS_SUCCESS {
        // SAFETY: cleanup display + fd on init failure.
        unsafe {
            let _ = (va.terminate)(display);
            libc::close(drm_fd);
        }
        return Err(format!(
            "vaInitialize failed: {}",
            va.status_string(init_status)
        ));
    }

    match probe_profile_capabilities(va, display, profile, preferred_rc) {
        Ok((rate_control, packed_headers, vendor)) => Ok(OpenedVaDevice {
            drm_fd,
            display,
            device_path: path.to_owned(),
            vendor,
            rate_control,
            packed_headers,
        }),
        Err(err) => {
            // SAFETY: cleanup initialized display + fd on capability mismatch.
            unsafe {
                let _ = (va.terminate)(display);
                libc::close(drm_fd);
            }
            Err(err)
        }
    }
}

/// Copies the NV12 luma and chroma planes into `upload_image` (repeating edge rows
/// across alignment padding) and DMAs the image onto `input_surface`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn upload_nv12_to_input_surface(
    va: &VaLib,
    display: VADisplay,
    upload_image: &VAImage,
    input_surface: VASurfaceID,
    width: u16,
    height: u16,
    aligned_w: u16,
    aligned_h: u16,
    y_plane: &[u8],
    uv_plane: &[u8],
) -> Result<(), String> {
    let mut mapped: *mut c_void = null_mut();
    // SAFETY: `upload_image.buf` is a valid VA buffer created by `vaCreateImage`.
    check_va(
        va,
        unsafe { (va.map_buffer)(display, upload_image.buf, &raw mut mapped) },
        "vaMapBuffer(upload_image)",
    )?;
    if mapped.is_null() {
        // SAFETY: unmap non-usable mapping just in case.
        unsafe {
            let _ = (va.unmap_buffer)(display, upload_image.buf);
        }
        return Err("vaMapBuffer(upload_image) returned null".to_owned());
    }

    let copy_res = copy_nv12_into_mapped_image(
        upload_image,
        mapped.cast::<u8>(),
        width,
        height,
        aligned_w,
        aligned_h,
        y_plane,
        uv_plane,
    );

    // SAFETY: always unmap `upload_image.buf` after mapping succeeded.
    let unmap_status = unsafe { (va.unmap_buffer)(display, upload_image.buf) };
    copy_res?;
    check_va(va, unmap_status, "vaUnmapBuffer(upload_image)")?;

    // SAFETY: transfers uploaded NV12 image to `input_surface`.
    check_va(
        va,
        unsafe {
            (va.put_image)(
                display,
                input_surface,
                upload_image.image_id,
                0,
                0,
                c_uint::from(aligned_w),
                c_uint::from(aligned_h),
                0,
                0,
                c_uint::from(aligned_w),
                c_uint::from(aligned_h),
            )
        },
        "vaPutImage",
    )
}

/// Writes `y_plane` and `uv_plane` into the mapped `VAImage` staging buffer with edge padding.
#[allow(clippy::too_many_arguments)]
fn copy_nv12_into_mapped_image(
    upload_image: &VAImage,
    dst_base: *mut u8,
    width: u16,
    height: u16,
    aligned_w: u16,
    aligned_h: u16,
    y_plane: &[u8],
    uv_plane: &[u8],
) -> Result<(), String> {
    let total_size = usize::try_from(upload_image.data_size)
        .map_err(|_| "image data_size overflow".to_owned())?;
    let w = usize::from(width);
    let h = usize::from(height);
    let aligned_w = usize::from(aligned_w);
    let aligned_h = usize::from(aligned_h);

    let y_off =
        usize::try_from(upload_image.offsets[0]).map_err(|_| "y offset overflow".to_owned())?;
    let y_pitch =
        usize::try_from(upload_image.pitches[0]).map_err(|_| "y pitch overflow".to_owned())?;
    let uv_off =
        usize::try_from(upload_image.offsets[1]).map_err(|_| "uv offset overflow".to_owned())?;
    let uv_pitch =
        usize::try_from(upload_image.pitches[1]).map_err(|_| "uv pitch overflow".to_owned())?;

    let y_needed = y_off.saturating_add(y_pitch.saturating_mul(aligned_h));
    let uv_needed = uv_off.saturating_add(uv_pitch.saturating_mul(aligned_h / 2));
    if y_pitch < aligned_w
        || uv_pitch < aligned_w
        || y_needed > total_size
        || uv_needed > total_size
    {
        return Err("VAImage NV12 buffer smaller than required pitches".to_owned());
    }

    for row in 0..aligned_h {
        let src_row_idx = row.min(h.saturating_sub(1));
        let src_start = src_row_idx.saturating_mul(w);
        let Some(src_slice) = y_plane.get(src_start..src_start.saturating_add(w)) else {
            return Err("Y plane row out of bounds".to_owned());
        };
        let dst_off = y_off.saturating_add(row.saturating_mul(y_pitch));
        // SAFETY: `dst_off + aligned_w <= y_needed <= total_size`.
        unsafe {
            let dst_row = dst_base.add(dst_off);
            copy_nonoverlapping(src_slice.as_ptr(), dst_row, w);
            if aligned_w > w {
                let pad = src_slice.last().copied().unwrap_or(0);
                slice::from_raw_parts_mut(dst_row.add(w), aligned_w.saturating_sub(w)).fill(pad);
            }
        }
    }

    let half_h = h / 2;
    for row in 0..(aligned_h / 2) {
        let src_row_idx = row.min(half_h.saturating_sub(1));
        let src_start = src_row_idx.saturating_mul(w);
        let Some(src_slice) = uv_plane.get(src_start..src_start.saturating_add(w)) else {
            return Err("UV plane row out of bounds".to_owned());
        };
        let dst_off = uv_off.saturating_add(row.saturating_mul(uv_pitch));
        // SAFETY: `dst_off + aligned_w <= uv_needed <= total_size`.
        unsafe {
            let dst_row = dst_base.add(dst_off);
            copy_nonoverlapping(src_slice.as_ptr(), dst_row, w);
            if aligned_w > w {
                let u_pad = src_slice.get(w.saturating_sub(2)).copied().unwrap_or(128);
                let v_pad = src_slice.get(w.saturating_sub(1)).copied().unwrap_or(128);
                let pad_slice =
                    slice::from_raw_parts_mut(dst_row.add(w), aligned_w.saturating_sub(w));
                for pair in pad_slice.as_chunks_mut::<2>().0 {
                    *pair = [u_pad, v_pad];
                }
            }
        }
    }
    Ok(())
}

/// Returns a descriptive error when a `VACodedBufferSegment::status` flags a corrupted or
/// truncated bitstream that would desynchronize the remote decoder's reference picture buffer.
const fn coded_buffer_status_error(status: u32) -> Option<&'static str> {
    if (status & VA_CODED_BUF_STATUS_BAD_BITSTREAM) != 0 {
        Some("VA-API coded buffer reported BAD_BITSTREAM")
    } else if (status & VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK) != 0 {
        Some("VA-API coded buffer reported SLICE_OVERFLOW")
    } else if (status & VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW) != 0 {
        Some("VA-API coded buffer reported FRAME_SIZE_OVERFLOW")
    } else {
        None
    }
}

/// Reads all segments from `coded_buf` into a contiguous Annex-B byte vector, rejecting empty,
/// overflowed, or corrupted bitstreams before the caller advances DPB state.
pub(crate) fn read_coded_buffer(
    va: &VaLib,
    display: VADisplay,
    coded_buf: VABufferID,
) -> Result<Vec<u8>, String> {
    let mut mapped: *mut c_void = null_mut();
    // SAFETY: `coded_buf` is valid and `vaSyncSurface` has completed.
    check_va(
        va,
        unsafe { (va.map_buffer)(display, coded_buf, &raw mut mapped) },
        "vaMapBuffer(coded_buf)",
    )?;

    let mut out = Vec::new();
    let mut status_err: Option<&'static str> = None;
    let mut seg_ptr = mapped.cast::<VACodedBufferSegment>();
    while !seg_ptr.is_null() {
        // SAFETY: VA-API links valid `VACodedBufferSegment` nodes ending with NULL.
        let seg = unsafe { &*seg_ptr };
        if status_err.is_none() {
            status_err = coded_buffer_status_error(seg.status);
        }
        let seg_len = usize::try_from(seg.size).unwrap_or(0);
        if seg_len > 0 && !seg.buf.is_null() {
            // SAFETY: `seg.buf` holds `seg.size` bytes of encoded bitstream data.
            let bytes = unsafe { slice::from_raw_parts(seg.buf.cast::<u8>(), seg_len) };
            out.extend_from_slice(bytes);
        }
        seg_ptr = seg.next.cast::<VACodedBufferSegment>();
    }

    // SAFETY: always unmap `coded_buf` before inspecting segment status or length.
    check_va(
        va,
        unsafe { (va.unmap_buffer)(display, coded_buf) },
        "vaUnmapBuffer(coded_buf)",
    )?;
    if let Some(err) = status_err {
        return Err(err.to_owned());
    }
    if out.is_empty() {
        return Err("VA-API produced empty coded bitstream".to_owned());
    }
    Ok(out)
}

/// Creates a VA buffer initialized from a typed struct reference.
pub(crate) fn create_buffer_from_ref<T>(
    va: &VaLib,
    display: VADisplay,
    context_id: VAContextID,
    buf_type: ffi::sys::VABufferType,
    value: &mut T,
) -> Result<VABufferID, String> {
    let size = c_uint::try_from(size_of::<T>()).map_err(|_| "buffer size overflow".to_owned())?;
    let mut buf_id: VABufferID = VA_INVALID_ID;
    // SAFETY: `value` is valid for `size_of::<T>()` bytes and copied by `vaCreateBuffer`.
    check_va(
        va,
        unsafe {
            (va.create_buffer)(
                display,
                context_id,
                buf_type,
                size,
                1,
                std::ptr::from_mut(value).cast::<c_void>(),
                &raw mut buf_id,
            )
        },
        "vaCreateBuffer",
    )?;
    Ok(buf_id)
}

/// Appends packed-header parameter and data VA buffers for `nal` to `buffers`.
pub(crate) fn push_packed_header(
    va: &VaLib,
    display: VADisplay,
    context_id: VAContextID,
    buffers: &mut Vec<VABufferID>,
    header_type: u32,
    nal: &PackedNal,
) -> Result<(), String> {
    // SAFETY: zero-initializing C POD struct.
    let mut param: VAEncPackedHeaderParameterBuffer = unsafe { zeroed() };
    param.type_ = header_type;
    param.bit_length = nal.bit_length;
    param.has_emulation_bytes = 1;
    buffers.push(create_buffer_from_ref(
        va,
        display,
        context_id,
        VAEncPackedHeaderParameterBufferType,
        &mut param,
    )?);

    let mut data_bytes = nal.bytes.clone();
    let data_len = c_uint::try_from(data_bytes.len())
        .map_err(|_| "packed header length overflow".to_owned())?;
    let mut data_buf_id: VABufferID = VA_INVALID_ID;
    // SAFETY: `data_bytes` holds `data_len` bytes copied by `vaCreateBuffer`.
    check_va(
        va,
        unsafe {
            (va.create_buffer)(
                display,
                context_id,
                VAEncPackedHeaderDataBufferType,
                data_len,
                1,
                data_bytes.as_mut_ptr().cast::<c_void>(),
                &raw mut data_buf_id,
            )
        },
        "vaCreateBuffer(packed_header_data)",
    )?;
    buffers.push(data_buf_id);
    Ok(())
}

/// Creates a `VAEncMiscParameterBuffer` containing `VAEncMiscParameterRateControl`.
pub(crate) fn create_misc_rate_control_buffer(
    va: &VaLib,
    display: VADisplay,
    context_id: VAContextID,
    bitrate_bps: u32,
    qp: u8,
) -> Result<VABufferID, String> {
    #[repr(C)]
    struct MiscRc {
        /// VA misc buffer header (`type = VAEncMiscParameterTypeRateControl`).
        header: VAEncMiscParameterBuffer,
        /// Rate control parameters payload.
        rc: VAEncMiscParameterRateControl,
    }
    // SAFETY: zero-initializing C POD struct.
    let mut misc: MiscRc = unsafe { zeroed() };
    misc.header.type_ = VAEncMiscParameterTypeRateControl;
    misc.rc.bits_per_second = bitrate_bps;
    misc.rc.target_percentage = 80;
    misc.rc.window_size = 1000;
    misc.rc.initial_qp = u32::from(qp);
    misc.rc.min_qp = 18;
    misc.rc.max_qp = 42;
    create_buffer_from_ref(
        va,
        display,
        context_id,
        VAEncMiscParameterBufferType,
        &mut misc,
    )
}

/// Creates a `VAEncMiscParameterBuffer` containing `VAEncMiscParameterFrameRate`.
pub(crate) fn create_misc_framerate_buffer(
    va: &VaLib,
    display: VADisplay,
    context_id: VAContextID,
    fps: u32,
) -> Result<VABufferID, String> {
    #[repr(C)]
    struct MiscFps {
        /// VA misc buffer header (`type = VAEncMiscParameterTypeFrameRate`).
        header: VAEncMiscParameterBuffer,
        /// Frame rate payload.
        fps: VAEncMiscParameterFrameRate,
    }
    // SAFETY: zero-initializing C POD struct.
    let mut misc: MiscFps = unsafe { zeroed() };
    misc.header.type_ = VAEncMiscParameterTypeFrameRate;
    misc.fps.framerate = fps;
    create_buffer_from_ref(
        va,
        display,
        context_id,
        VAEncMiscParameterBufferType,
        &mut misc,
    )
}

impl VaapiH264Encoder {
    /// Builds `VAEncSequenceParameterBufferH264` matching [`build_sps`].
    fn build_seq_param(&self) -> VAEncSequenceParameterBufferH264 {
        // SAFETY: zero-initializing C POD struct.
        let mut seq: VAEncSequenceParameterBufferH264 = unsafe { zeroed() };
        seq.seq_parameter_set_id = 0;
        seq.level_idc = 51;
        seq.intra_period = 0;
        seq.intra_idr_period = 0;
        seq.ip_period = 1;
        seq.bits_per_second = self.session.bitrate_bps;
        seq.max_num_ref_frames = self.max_ref_frames;
        seq.picture_width_in_mbs = self.width_in_mbs;
        seq.picture_height_in_mbs = self.height_in_mbs;

        // SAFETY: writing bitfield union inside POD struct.
        unsafe {
            seq.seq_fields.bits.set_chroma_format_idc(1);
            seq.seq_fields.bits.set_frame_mbs_only_flag(1);
            seq.seq_fields.bits.set_direct_8x8_inference_flag(1);
            seq.seq_fields.bits.set_log2_max_frame_num_minus4(0);
            seq.seq_fields.bits.set_pic_order_cnt_type(0);
            seq.seq_fields.bits.set_log2_max_pic_order_cnt_lsb_minus4(4);
        }

        let (crop_right, crop_bottom) = self.session.crop_offsets();
        if crop_right > 0 || crop_bottom > 0 {
            seq.frame_cropping_flag = 1;
            seq.frame_crop_right_offset = crop_right;
            seq.frame_crop_bottom_offset = crop_bottom;
        }

        seq.vui_parameters_present_flag = 1;
        // SAFETY: writing VUI bitfield union inside POD struct.
        unsafe {
            seq.vui_fields.bits.set_timing_info_present_flag(1);
            seq.vui_fields.bits.set_bitstream_restriction_flag(1);
            seq.vui_fields.bits.set_log2_max_mv_length_horizontal(16);
            seq.vui_fields.bits.set_log2_max_mv_length_vertical(16);
            seq.vui_fields
                .bits
                .set_motion_vectors_over_pic_boundaries_flag(1);
        }
        seq.num_units_in_tick = 1;
        seq.time_scale = self.session.fps.saturating_mul(2);
        seq
    }

    /// Builds `VAEncPictureParameterBufferH264` for an IDR, non-IDR I, or P frame.
    fn build_pic_param(&self, params: &FrameSubmitParams) -> VAEncPictureParameterBufferH264 {
        let is_idr = matches!(params.kind, SliceKind::Idr);
        // SAFETY: zero-initializing C POD struct.
        let mut pic: VAEncPictureParameterBufferH264 = unsafe { zeroed() };
        pic.CurrPic = VAPictureH264 {
            picture_id: params.curr_recon,
            frame_idx: u32::from(params.frame_num),
            flags: 0,
            TopFieldOrderCnt: params.poc,
            BottomFieldOrderCnt: params.poc,
            va_reserved: [0; 4],
        };
        for slot in &mut pic.ReferenceFrames {
            *slot = invalid_va_pic_h264();
        }
        let mut ref_idx = 0usize;
        for ref_slot in params.dpb_refs.into_iter().flatten() {
            if let Some(dst) = pic.ReferenceFrames.get_mut(ref_idx) {
                *dst = VAPictureH264 {
                    picture_id: ref_slot.surface,
                    frame_idx: u32::from(ref_slot.frame_num),
                    flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                    TopFieldOrderCnt: ref_slot.poc,
                    BottomFieldOrderCnt: ref_slot.poc,
                    va_reserved: [0; 4],
                };
                ref_idx = ref_idx.saturating_add(1);
            }
        }
        pic.coded_buf = self.session.coded_buf;
        pic.pic_parameter_set_id = 0;
        pic.seq_parameter_set_id = 0;
        pic.last_picture = 0;
        pic.frame_num = params.frame_num;
        pic.pic_init_qp = self.session.qp;
        pic.num_ref_idx_l0_active_minus1 = 0;
        pic.num_ref_idx_l1_active_minus1 = 0;
        pic.chroma_qp_index_offset = 0;
        pic.second_chroma_qp_index_offset = 0;

        // SAFETY: writing picture bitfield union inside POD struct.
        unsafe {
            pic.pic_fields.bits.set_idr_pic_flag(u32::from(is_idr));
            pic.pic_fields.bits.set_reference_pic_flag(1);
            pic.pic_fields.bits.set_entropy_coding_mode_flag(0);
            pic.pic_fields
                .bits
                .set_deblocking_filter_control_present_flag(1);
        }
        pic
    }

    /// Builds `VAEncSliceParameterBufferH264` covering the entire picture in one slice.
    fn build_slice_param(&self, params: &FrameSubmitParams) -> VAEncSliceParameterBufferH264 {
        let is_intra = matches!(params.kind, SliceKind::Idr | SliceKind::IntraNonIdr);
        // SAFETY: zero-initializing C POD struct.
        let mut slice_param: VAEncSliceParameterBufferH264 = unsafe { zeroed() };
        slice_param.macroblock_address = 0;
        slice_param.num_macroblocks =
            u32::from(self.width_in_mbs).saturating_mul(u32::from(self.height_in_mbs));
        slice_param.macroblock_info = VA_INVALID_ID;
        slice_param.slice_type = if is_intra { 2 } else { 0 };
        slice_param.pic_parameter_set_id = 0;
        slice_param.idr_pic_id = params.idr_pic_id;
        slice_param.pic_order_cnt_lsb = u16::try_from(params.poc & 0xff).unwrap_or(0);

        for slot in &mut slice_param.RefPicList0 {
            *slot = invalid_va_pic_h264();
        }
        for slot in &mut slice_param.RefPicList1 {
            *slot = invalid_va_pic_h264();
        }
        if !is_intra && let Some(ref_slot) = params.active_ref {
            slice_param.RefPicList0[0] = VAPictureH264 {
                picture_id: ref_slot.surface,
                frame_idx: u32::from(ref_slot.frame_num),
                flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                TopFieldOrderCnt: ref_slot.poc,
                BottomFieldOrderCnt: ref_slot.poc,
                va_reserved: [0; 4],
            };
        }
        slice_param.slice_qp_delta = params.slice_qp_delta;
        slice_param.disable_deblocking_filter_idc = 0;
        slice_param.slice_alpha_c0_offset_div2 = 0;
        slice_param.slice_beta_offset_div2 = 0;
        slice_param
    }
}

/// Allocated VA-API resources owned by a VA-API encoder.
pub(crate) struct AllocatedVaResources {
    /// Active config ID.
    pub(crate) config_id: VAConfigID,
    /// Active context ID.
    pub(crate) context_id: VAContextID,
    /// Input + three reconstructed surfaces.
    pub(crate) surfaces: [VASurfaceID; SURFACE_COUNT],
    /// Staging NV12 `VAImage`.
    pub(crate) upload_image: VAImage,
    /// Coded bitstream output buffer.
    pub(crate) coded_buf: VABufferID,
}

/// Allocates `VAConfig`, 4 NV12 surfaces, `VAContext`, staging `VAImage`, and coded buffer,
/// rolling back partial allocations on error.
pub(crate) fn allocate_va_resources(
    va: &VaLib,
    dev: &OpenedVaDevice,
    profile: VAProfile,
    aligned_w: u16,
    aligned_h: u16,
) -> Result<AllocatedVaResources, String> {
    let config_id = create_va_config(va, dev, profile)?;
    let surfaces = match create_nv12_surfaces(va, dev.display, aligned_w, aligned_h) {
        Ok(surfs) => surfs,
        Err(err) => {
            // SAFETY: destroy config on failure.
            unsafe {
                let _ = (va.destroy_config)(dev.display, config_id);
            }
            return Err(err);
        }
    };

    let num_surfaces = c_int::try_from(SURFACE_COUNT).unwrap_or(4);
    let mut context_id: VAContextID = VA_INVALID_ID;
    let mut surfaces_mut = surfaces;
    // SAFETY: `surfaces_mut` and `config_id` are valid on `dev.display`.
    let ctx_status = unsafe {
        (va.create_context)(
            dev.display,
            config_id,
            c_int::from(aligned_w),
            c_int::from(aligned_h),
            c_int::try_from(VA_PROGRESSIVE).unwrap_or(0),
            surfaces_mut.as_mut_ptr(),
            num_surfaces,
            &raw mut context_id,
        )
    };
    if ctx_status != STATUS_SUCCESS {
        // SAFETY: rollback surfaces and config on failure.
        unsafe {
            let _ = (va.destroy_surfaces)(dev.display, surfaces_mut.as_mut_ptr(), num_surfaces);
            let _ = (va.destroy_config)(dev.display, config_id);
        }
        return Err(format!(
            "vaCreateContext failed: {}",
            va.status_string(ctx_status)
        ));
    }

    let upload_image = match create_nv12_image(va, dev.display, aligned_w, aligned_h) {
        Ok(img) => img,
        Err(err) => {
            // SAFETY: rollback context, surfaces, and config on failure.
            unsafe {
                let _ = (va.destroy_context)(dev.display, context_id);
                let _ = (va.destroy_surfaces)(dev.display, surfaces_mut.as_mut_ptr(), num_surfaces);
                let _ = (va.destroy_config)(dev.display, config_id);
            }
            return Err(err);
        }
    };

    let coded_size = u32::from(aligned_w)
        .saturating_mul(u32::from(aligned_h))
        .saturating_mul(3)
        .saturating_div(2)
        .max(256 * 1024);
    let mut coded_buf: VABufferID = VA_INVALID_ID;
    // SAFETY: `dev.display` and `context_id` are valid.
    let buf_status = unsafe {
        (va.create_buffer)(
            dev.display,
            context_id,
            VAEncCodedBufferType,
            coded_size,
            1,
            null_mut(),
            &raw mut coded_buf,
        )
    };
    if buf_status != STATUS_SUCCESS {
        // SAFETY: rollback image, context, surfaces, and config on failure.
        unsafe {
            let _ = (va.destroy_image)(dev.display, upload_image.image_id);
            let _ = (va.destroy_context)(dev.display, context_id);
            let _ = (va.destroy_surfaces)(dev.display, surfaces_mut.as_mut_ptr(), num_surfaces);
            let _ = (va.destroy_config)(dev.display, config_id);
        }
        return Err(format!(
            "vaCreateBuffer(coded_buf) failed: {}",
            va.status_string(buf_status)
        ));
    }

    Ok(AllocatedVaResources {
        config_id,
        context_id,
        surfaces: surfaces_mut,
        upload_image,
        coded_buf,
    })
}

/// Creates a `VAConfigID` for `profile` + `VAEntrypointEncSlice` with negotiated attributes.
fn create_va_config(
    va: &VaLib,
    dev: &OpenedVaDevice,
    profile: VAProfile,
) -> Result<VAConfigID, String> {
    let rc_flag = match dev.rate_control {
        VaapiRateControl::Cqp => VA_RC_CQP,
        VaapiRateControl::Vbr => VA_RC_VBR,
    };
    let mut attribs = vec![
        VAConfigAttrib {
            type_: VAConfigAttribRTFormat,
            value: VA_RT_FORMAT_YUV420,
        },
        VAConfigAttrib {
            type_: VAConfigAttribRateControl,
            value: rc_flag,
        },
    ];
    if dev.packed_headers != 0 {
        attribs.push(VAConfigAttrib {
            type_: VAConfigAttribEncPackedHeaders,
            value: dev.packed_headers,
        });
    }
    let num_attribs =
        c_int::try_from(attribs.len()).map_err(|_| "config attrib length overflow".to_owned())?;
    let mut config_id: VAConfigID = VA_INVALID_ID;
    // SAFETY: `dev.display` is initialized and `attribs` is valid for `num_attribs`.
    check_va(
        va,
        unsafe {
            (va.create_config)(
                dev.display,
                profile,
                VAEntrypointEncSlice,
                attribs.as_mut_ptr(),
                num_attribs,
                &raw mut config_id,
            )
        },
        "vaCreateConfig",
    )?;
    Ok(config_id)
}

/// Allocates 4 NV12 VA surfaces (`input`, `recon[0]`, `recon[1]`, `recon[2]`).
fn create_nv12_surfaces(
    va: &VaLib,
    display: VADisplay,
    aligned_w: u16,
    aligned_h: u16,
) -> Result<[VASurfaceID; SURFACE_COUNT], String> {
    // SAFETY: zero-initializing C POD struct.
    let mut surface_attrib: VASurfaceAttrib = unsafe { zeroed() };
    surface_attrib.type_ = VASurfaceAttribPixelFormat;
    surface_attrib.flags = VA_SURFACE_ATTRIB_SETTABLE;
    surface_attrib.value.type_ = VAGenericValueTypeInteger;
    surface_attrib.value.value.i = i32::from_ne_bytes(FOURCC_NV12.to_ne_bytes());

    let mut surfaces = [VA_INVALID_SURFACE; SURFACE_COUNT];
    let num_surfaces = c_uint::try_from(SURFACE_COUNT).unwrap_or(4);
    // SAFETY: `display` is initialized and `surfaces` holds `SURFACE_COUNT` slots.
    check_va(
        va,
        unsafe {
            (va.create_surfaces)(
                display,
                VA_RT_FORMAT_YUV420,
                c_uint::from(aligned_w),
                c_uint::from(aligned_h),
                surfaces.as_mut_ptr(),
                num_surfaces,
                &raw mut surface_attrib,
                1,
            )
        },
        "vaCreateSurfaces",
    )?;
    Ok(surfaces)
}

/// Returns candidate DRM render node paths to probe in order.
pub(crate) fn candidate_drm_devices() -> Vec<String> {
    if let Ok(explicit) = std::env::var("FERRDP_VAAPI_DEVICE")
        && !explicit.is_empty()
    {
        return vec![explicit];
    }
    (128u32..136)
        .map(|idx| format!("/dev/dri/renderD{idx}"))
        .collect()
}

/// Checks whether `display` advertises `profile` + `VAEntrypointEncSlice`.
fn verify_profile_and_entrypoint(
    va: &VaLib,
    display: VADisplay,
    profile: VAProfile,
) -> Result<(), String> {
    // SAFETY: `display` is initialized.
    let max_profiles = unsafe { (va.max_num_profiles)(display) };
    let max_profiles_len = usize::try_from(max_profiles).unwrap_or(0);
    if max_profiles_len == 0 {
        return Err("no VA profiles exposed".to_owned());
    }
    let mut profiles = vec![VAProfile::default(); max_profiles_len];
    let mut num_profiles: c_int = 0;
    // SAFETY: `profiles` has capacity `max_profiles_len`.
    check_va(
        va,
        unsafe {
            (va.query_config_profiles)(display, profiles.as_mut_ptr(), &raw mut num_profiles)
        },
        "vaQueryConfigProfiles",
    )?;
    let count = usize::try_from(num_profiles)
        .unwrap_or(0)
        .min(profiles.len());
    if !profiles
        .get(..count)
        .is_some_and(|list| list.contains(&profile))
    {
        return Err(format!("VA profile {profile} not supported"));
    }

    // SAFETY: `display` is initialized.
    let max_entrypoints = unsafe { (va.max_num_entrypoints)(display) };
    let max_ep_len = usize::try_from(max_entrypoints).unwrap_or(0);
    let mut entrypoints = vec![VAEntrypoint::default(); max_ep_len];
    let mut num_entrypoints: c_int = 0;
    // SAFETY: `entrypoints` has capacity `max_ep_len`.
    check_va(
        va,
        unsafe {
            (va.query_config_entrypoints)(
                display,
                profile,
                entrypoints.as_mut_ptr(),
                &raw mut num_entrypoints,
            )
        },
        "vaQueryConfigEntrypoints",
    )?;
    let ep_count = usize::try_from(num_entrypoints)
        .unwrap_or(0)
        .min(entrypoints.len());
    if !entrypoints
        .get(..ep_count)
        .is_some_and(|list| list.contains(&VAEntrypointEncSlice))
    {
        return Err("VAEntrypointEncSlice not supported".to_owned());
    }
    Ok(())
}

/// Checks whether `display` supports `profile` + `VAEntrypointEncSlice` with YUV420 surfaces
/// and returns the negotiated rate control, packed-header mask, and vendor.
fn probe_profile_capabilities(
    va: &VaLib,
    display: VADisplay,
    profile: VAProfile,
    preferred_rc: VaapiRateControl,
) -> Result<(VaapiRateControl, u32, String), String> {
    verify_profile_and_entrypoint(va, display, profile)?;

    let mut attribs = [
        VAConfigAttrib {
            type_: VAConfigAttribRTFormat,
            value: 0,
        },
        VAConfigAttrib {
            type_: VAConfigAttribRateControl,
            value: 0,
        },
        VAConfigAttrib {
            type_: VAConfigAttribEncPackedHeaders,
            value: 0,
        },
    ];
    // SAFETY: `attribs` holds 3 elements.
    check_va(
        va,
        unsafe {
            (va.get_config_attributes)(
                display,
                profile,
                VAEntrypointEncSlice,
                attribs.as_mut_ptr(),
                3,
            )
        },
        "vaGetConfigAttributes",
    )?;

    if (attribs[0].value & VA_RT_FORMAT_YUV420) == 0 {
        return Err("VA_RT_FORMAT_YUV420 not supported".to_owned());
    }

    let rc_caps = attribs[1].value;
    let selected_rc = match preferred_rc {
        VaapiRateControl::Cqp => {
            if (rc_caps & VA_RC_CQP) != 0 {
                VaapiRateControl::Cqp
            } else if (rc_caps & VA_RC_VBR) != 0 {
                VaapiRateControl::Vbr
            } else {
                return Err("neither VA_RC_CQP nor VA_RC_VBR supported".to_owned());
            }
        }
        VaapiRateControl::Vbr => {
            if (rc_caps & VA_RC_VBR) != 0 {
                VaapiRateControl::Vbr
            } else if (rc_caps & VA_RC_CQP) != 0 {
                VaapiRateControl::Cqp
            } else {
                return Err("neither VA_RC_VBR nor VA_RC_CQP supported".to_owned());
            }
        }
    };

    let wanted_packed =
        VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE;
    let packed_caps = if attribs[2].value == VA_INVALID_ID {
        0
    } else {
        attribs[2].value & wanted_packed
    };

    // SAFETY: `vaQueryVendorString` returns a static NUL-terminated string or NULL.
    let vendor_ptr = unsafe { (va.query_vendor_string)(display) };
    let vendor = if vendor_ptr.is_null() {
        "unknown".to_owned()
    } else {
        // SAFETY: non-null static C string owned by libva.
        unsafe { CStr::from_ptr(vendor_ptr) }
            .to_string_lossy()
            .into_owned()
    };

    Ok((selected_rc, packed_caps, vendor))
}

/// Allocates an NV12 `VAImage` matching `aligned_w x aligned_h` from `vaQueryImageFormats`.
fn create_nv12_image(
    va: &VaLib,
    display: VADisplay,
    aligned_w: u16,
    aligned_h: u16,
) -> Result<VAImage, String> {
    // SAFETY: `display` is initialized.
    let max_fmts = unsafe { (va.max_num_image_formats)(display) };
    let max_len = usize::try_from(max_fmts).unwrap_or(0);
    if max_len == 0 {
        return Err("no VA image formats exposed".to_owned());
    }
    // SAFETY: zero-initializing POD array.
    let mut formats: Vec<VAImageFormat> = vec![unsafe { zeroed() }; max_len];
    let mut num_fmts: c_int = 0;
    // SAFETY: `formats` has space for `max_len` entries.
    check_va(
        va,
        unsafe { (va.query_image_formats)(display, formats.as_mut_ptr(), &raw mut num_fmts) },
        "vaQueryImageFormats",
    )?;
    let count = usize::try_from(num_fmts).unwrap_or(0).min(formats.len());
    let mut nv12_fmt = formats
        .get(..count)
        .and_then(|list| list.iter().find(|fmt| fmt.fourcc == FOURCC_NV12))
        .copied()
        .ok_or_else(|| "VAImage NV12 format not supported by driver".to_owned())?;

    // SAFETY: zero-initializing output `VAImage`.
    let mut image: VAImage = unsafe { zeroed() };
    // SAFETY: `display` is initialized and `nv12_fmt` is supported.
    check_va(
        va,
        unsafe {
            (va.create_image)(
                display,
                &raw mut nv12_fmt,
                c_int::from(aligned_w),
                c_int::from(aligned_h),
                &raw mut image,
            )
        },
        "vaCreateImage(NV12)",
    )?;
    Ok(image)
}

/// Returns an invalid `VAPictureH264` sentinel entry for unused DPB/ref-list slots.
const fn invalid_va_pic_h264() -> VAPictureH264 {
    VAPictureH264 {
        picture_id: VA_INVALID_SURFACE,
        frame_idx: 0,
        flags: VA_PICTURE_H264_INVALID,
        TopFieldOrderCnt: 0,
        BottomFieldOrderCnt: 0,
        va_reserved: [0; 4],
    }
}

/// Converts a `VAStatus` into `Ok(())` or a descriptive error string.
pub(crate) fn check_va(va: &VaLib, status: VAStatus, op: &str) -> Result<(), String> {
    if status == STATUS_SUCCESS {
        Ok(())
    } else {
        Err(format!("{op} failed: {}", va.status_string(status)))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// Returns `true` when `FERRDP_REQUIRE_HW_TESTS=1` forbids silently skipping GPU tests.
    fn require_hw_tests() -> bool {
        std::env::var("FERRDP_REQUIRE_HW_TESTS").as_deref() == Ok("1")
    }

    /// Unwraps an encoder initialization result, panicking if `FERRDP_REQUIRE_HW_TESTS=1`
    /// or returning `None` so headless CI without `/dev/dri` can skip gracefully.
    fn open_hw_or_skip<T>(res: Result<T, String>, label: &str) -> Option<T> {
        match res {
            Ok(enc) => Some(enc),
            Err(err) => {
                assert!(
                    !require_hw_tests(),
                    "FERRDP_REQUIRE_HW_TESTS=1 set, but {label} failed to initialize: {err}"
                );
                None
            }
        }
    }

    #[test]
    fn encodes_1080p_nv12_when_vaapi_hardware_is_present() {
        let width = 1920u16;
        let height = 1080u16;
        let mode = if std::env::var("VAAPI_TEST_MODE").as_deref() == Ok("vbr") {
            VaapiRateControl::Vbr
        } else {
            VaapiRateControl::Cqp
        };
        let cfg = VaapiEncoderConfig {
            width,
            height,
            fps: 60,
            qp: 24,
            bitrate_bps: 15_250_000,
            rate_control: mode,
        };
        let Some(mut enc) = open_hw_or_skip(VaapiH264Encoder::new(cfg), "VaapiH264Encoder") else {
            return;
        };

        let w = usize::from(width);
        let h = usize::from(height);
        let mut y = vec![32u8; w.saturating_mul(h)];
        let mut uv = vec![128u8; w.saturating_mul(h / 2)];
        let mut stream = Vec::new();
        let mut total_bytes = 0usize;

        let start = Instant::now();
        for frame_idx in 0u32..60 {
            let bar_x = usize::try_from(frame_idx.saturating_mul(24) % 1600).unwrap_or(0);
            for row in 200usize..400 {
                let row_start = row.saturating_mul(w).saturating_add(bar_x);
                if let Some(slice) = y.get_mut(row_start..row_start.saturating_add(200)) {
                    slice.fill(235);
                }
            }
            if let Some(first_uv) = uv.get_mut(0..w) {
                let val = u8::try_from(100u32.saturating_add(frame_idx % 60)).unwrap_or(128);
                first_uv.fill(val);
            }
            let force_idr = frame_idx == 0 || frame_idx == 30;
            let res = enc.encode_nv12(&y, &uv, force_idr);
            assert!(
                res.is_ok(),
                "VA-API encode failed on frame {frame_idx}: {res:?}"
            );
            let Ok(nal) = res else {
                return;
            };
            assert!(
                nal.starts_with(&[0, 0, 0, 1]) || nal.starts_with(&[0, 0, 1]),
                "frame {frame_idx} missing Annex-B start code"
            );
            total_bytes = total_bytes.saturating_add(nal.len());
            stream.extend_from_slice(&nal);
        }
        let elapsed = start.elapsed();
        eprintln!(
            "VA-API {:?} ({} / {}): 60 frames in {:.2} ms ({:.2} ms/frame), avg {} bytes/frame",
            enc.info().rate_control,
            enc.info().device_path,
            enc.info().vendor,
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1000.0 / 60.0,
            total_bytes / 60,
        );
        if let Ok(dump_path) = std::env::var("VAAPI_DUMP_H264")
            && !dump_path.is_empty()
        {
            let _ = std::fs::write(dump_path, &stream);
        }
    }

    #[test]
    fn encodes_300_continuous_p_frames_across_poc_wraparound() {
        let width = 320u16;
        let height = 240u16;
        let cfg = VaapiEncoderConfig {
            width,
            height,
            fps: 60,
            qp: 24,
            bitrate_bps: 4_000_000,
            rate_control: VaapiRateControl::Cqp,
        };
        let Some(mut enc) = open_hw_or_skip(VaapiH264Encoder::new(cfg), "VaapiH264Encoder") else {
            return;
        };

        let w = usize::from(width);
        let h = usize::from(height);
        let mut y = vec![16u8; w.saturating_mul(h)];
        let uv = vec![128u8; w.saturating_mul(h / 2)];
        let mut stream = Vec::new();

        for frame_idx in 0u32..300 {
            y.fill(16);
            // Encode a bright band whose Y coordinate advances strictly monotonically.
            let band_y = usize::try_from(frame_idx % 200).unwrap_or(0);
            for row in band_y..band_y.saturating_add(24) {
                let start = row.saturating_mul(w);
                if let Some(slice) = y.get_mut(start..start.saturating_add(w)) {
                    slice.fill(235);
                }
            }
            let nal = enc
                .encode_nv12(&y, &uv, frame_idx == 0)
                .unwrap_or_else(|e| panic!("encode failed on frame {frame_idx}: {e}"));
            assert!(
                nal.starts_with(&[0, 0, 0, 1]) || nal.starts_with(&[0, 0, 1]),
                "frame {frame_idx} missing Annex-B start code"
            );
            stream.extend_from_slice(&nal);
        }

        if let Ok(dump_path) = std::env::var("VAAPI_DUMP_300_H264")
            && !dump_path.is_empty()
        {
            let _ = std::fs::write(dump_path, &stream);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn encodes_adaptive_qp_and_single_stream_avc444_cleanly() {
        let cfg = VaapiEncoderConfig {
            width: 1920,
            height: 1200,
            fps: 60,
            qp: 24,
            bitrate_bps: 12_000_000,
            rate_control: VaapiRateControl::Cqp,
        };
        let Some(mut enc) = open_hw_or_skip(
            VaapiH264Encoder::new_avc444(cfg),
            "VaapiH264Encoder(AVC444)",
        ) else {
            return;
        };

        let w = 1920usize;
        let h = 1200usize;
        let mut luma_y = vec![24u8; w.saturating_mul(h)];
        let luma_uv = vec![128u8; w.saturating_mul(h / 2)];
        let mut chroma_y = vec![128u8; w.saturating_mul(h)];
        let chroma_uv = vec![128u8; w.saturating_mul(h / 2)];
        let mut interleaved = Vec::new();
        let qps = [24u8, 26, 29, 32, 27, 24];

        // Encode 40 pairs (80 subframes) crossing frame_num (mod 16) wraparound multiple times,
        // plus a mid-stream forced keyframe pair at index 20 to verify clean DPB recovery.
        let mut parsed_sps = None;
        let mut seq_in_gop = 0u16;
        let mut poc_in_gop = 0u16;

        for frame_idx in 0usize..40 {
            let force_kf = frame_idx == 0 || frame_idx == 20;
            let qp = qps.get(frame_idx % qps.len()).copied().unwrap_or(24);
            let row = (frame_idx % 40).saturating_mul(24);
            luma_y.fill(24);
            if let Some(slice) =
                luma_y.get_mut(row.saturating_mul(w)..row.saturating_add(32).saturating_mul(w))
            {
                slice.fill(220);
            }
            chroma_y.fill(128);
            if let Some(slice) =
                chroma_y.get_mut(row.saturating_mul(w)..row.saturating_add(32).saturating_mul(w))
            {
                slice.fill(168);
            }
            let (luma_nal, chroma_nal) = enc
                .encode_nv12_avc444_pair(
                    &luma_y,
                    &luma_uv,
                    &chroma_y,
                    &chroma_uv,
                    force_kf,
                    Some(qp),
                )
                .unwrap_or_else(|e| panic!("avc444 encode failed on pair {frame_idx}: {e}"));

            let luma_units = bitstream::inspect::split_annex_b_nals(&luma_nal);
            let chroma_units = bitstream::inspect::split_annex_b_nals(&chroma_nal);
            assert!(!luma_units.is_empty(), "luma pair {frame_idx} empty");
            assert!(!chroma_units.is_empty(), "chroma pair {frame_idx} empty");

            if let Some(sps_nal) = luma_units
                .iter()
                .copied()
                .find(|n| n.first().is_some_and(|&h| (h & 0x1f) == 7))
            {
                let sps = bitstream::inspect::parse_sps(sps_nal);
                assert_eq!(
                    sps.max_num_ref_frames, 2,
                    "AVC444 SPS must keep max_num_ref_frames == 2 for single-decoder DPB"
                );
                parsed_sps = Some(sps);
            }
            let sps = parsed_sps.expect("initial AVC444 keyframe must emit SPS");

            let luma_vcl = luma_units
                .iter()
                .copied()
                .find(|n| n.first().is_some_and(|&h| matches!(h & 0x1f, 1 | 5)))
                .expect("luma pair missing VCL slice NAL");
            let chroma_vcl = chroma_units
                .iter()
                .copied()
                .find(|n| n.first().is_some_and(|&h| matches!(h & 0x1f, 1 | 5)))
                .expect("chroma pair missing VCL slice NAL");

            let luma_hdr = bitstream::inspect::parse_slice_header(luma_vcl, sps);
            let chroma_hdr = bitstream::inspect::parse_slice_header(chroma_vcl, sps);

            if force_kf {
                assert_eq!(luma_hdr.nal_unit_type, 5, "luma keyframe must be IDR");
                assert_eq!(luma_hdr.slice_type, 2, "luma keyframe must be I-slice");
                assert_eq!(luma_hdr.frame_num, 0);
                assert_eq!(luma_hdr.pic_order_cnt_lsb, 0);

                // Critical MS-RDPEGFX invariant: chroma keyframe MUST NOT be an IDR (nal_unit_type 5),
                // otherwise it flushes luma from the client's single H.264 decoder DPB.
                assert_eq!(
                    chroma_hdr.nal_unit_type, 1,
                    "chroma keyframe must be non-IDR so luma stays in DPB"
                );
                assert!(
                    chroma_hdr.nal_ref_idc > 0,
                    "chroma keyframe must remain a DPB reference"
                );
                assert_eq!(chroma_hdr.slice_type, 2, "chroma keyframe must be I-slice");
                assert_eq!(chroma_hdr.frame_num, 1);
                assert_eq!(chroma_hdr.pic_order_cnt_lsb, 2);
                seq_in_gop = 2;
                poc_in_gop = 4;
            } else {
                assert_eq!(luma_hdr.nal_unit_type, 1);
                assert!(luma_hdr.nal_ref_idc > 0);
                assert_eq!(luma_hdr.slice_type, 0, "luma delta must be P-slice");
                assert_eq!(luma_hdr.frame_num, seq_in_gop & 0x0f);
                assert_eq!(luma_hdr.pic_order_cnt_lsb, poc_in_gop & 0xff);
                assert_eq!(
                    luma_hdr.ref_pic_list_mod_l0,
                    Some(vec![(0, 1)]),
                    "luma P-slice on pair {frame_idx} must reference currPicNum - 2 (previous luma)"
                );

                let chroma_fn = seq_in_gop.wrapping_add(1) & 0x0f;
                let chroma_poc = poc_in_gop.wrapping_add(2) & 0xff;
                assert_eq!(chroma_hdr.nal_unit_type, 1);
                assert!(chroma_hdr.nal_ref_idc > 0);
                assert_eq!(chroma_hdr.slice_type, 0, "chroma delta must be P-slice");
                assert_eq!(chroma_hdr.frame_num, chroma_fn);
                assert_eq!(chroma_hdr.pic_order_cnt_lsb, chroma_poc);
                assert_eq!(
                    chroma_hdr.ref_pic_list_mod_l0,
                    Some(vec![(0, 1)]),
                    "chroma P-slice on pair {frame_idx} must reference currPicNum - 2 (previous chroma)"
                );

                seq_in_gop = seq_in_gop.wrapping_add(2);
                poc_in_gop = poc_in_gop.wrapping_add(4);
            }

            interleaved.extend_from_slice(&luma_nal);
            interleaved.extend_from_slice(&chroma_nal);
        }

        if let Ok(dump_path) = std::env::var("VAAPI_DUMP_AVC444_INTERLEAVED")
            && !dump_path.is_empty()
        {
            let _ = std::fs::write(dump_path, &interleaved);
        }
    }

    #[test]
    fn rejects_avc444_pair_on_single_ref_avc420_encoder() {
        let cfg = VaapiEncoderConfig {
            width: 320,
            height: 240,
            fps: 60,
            qp: 24,
            bitrate_bps: 2_000_000,
            rate_control: VaapiRateControl::Cqp,
        };
        let Some(mut avc420_enc) = open_hw_or_skip(VaapiH264Encoder::new(cfg), "VaapiH264Encoder")
        else {
            return;
        };
        let y = vec![64u8; 320 * 240];
        let uv = vec![128u8; 320 * 120];
        let err = avc420_enc
            .encode_nv12_avc444_pair(&y, &uv, &y, &uv, true, None)
            .expect_err("AVC420 encoder must reject encode_nv12_avc444_pair");
        assert!(err.contains("new_avc444"), "unexpected error: {err}");
    }

    #[test]
    fn encodes_hevc_main_idr_and_p_frames_cleanly() {
        let width = 1920u16;
        let height = 1080u16;
        let cfg = VaapiEncoderConfig {
            width,
            height,
            fps: 60,
            qp: 24,
            bitrate_bps: 10_000_000,
            rate_control: VaapiRateControl::Cqp,
        };
        let Some(mut enc) = open_hw_or_skip(VaapiHevcEncoder::new(cfg), "VaapiHevcEncoder") else {
            return;
        };

        let w = usize::from(width);
        let h = usize::from(height);
        let mut y = vec![24u8; w.saturating_mul(h)];
        let uv = vec![128u8; w.saturating_mul(h / 2)];
        let mut stream = Vec::new();
        let qps = [24u8, 26, 28, 30, 25];

        for frame_idx in 0usize..30 {
            let force_kf = frame_idx == 0 || frame_idx == 15;
            let qp = qps.get(frame_idx % qps.len()).copied().unwrap_or(24);
            let row = (frame_idx % 20).saturating_mul(48);
            y.fill(24);
            if let Some(slice) =
                y.get_mut(row.saturating_mul(w)..row.saturating_add(48).saturating_mul(w))
            {
                slice.fill(230);
            }

            let (nal, is_kf) = enc
                .encode_nv12_with_qp(&y, &uv, force_kf, Some(qp))
                .unwrap_or_else(|e| panic!("HEVC encode failed on frame {frame_idx}: {e}"));
            assert_eq!(is_kf, force_kf, "frame {frame_idx} keyframe flag mismatch");
            let parsed = hevc_bitstream::parse_hevc_nal_types(&nal);
            let types: Vec<u8> = parsed.iter().map(|&(t, _)| t).collect();
            let sum_len: usize = parsed.iter().map(|&(_, l)| l).sum();
            assert_eq!(
                sum_len,
                nal.len(),
                "frame {frame_idx} NAL length sum mismatch"
            );
            if force_kf {
                assert!(types.contains(&hevc_bitstream::NAL_VPS), "missing VPS");
                assert!(types.contains(&hevc_bitstream::NAL_SPS), "missing SPS");
                assert!(types.contains(&hevc_bitstream::NAL_PPS), "missing PPS");
                assert!(
                    types.contains(&hevc_bitstream::NAL_IDR_W_RADL),
                    "missing IDR_W_RADL"
                );
            } else {
                assert!(
                    types.contains(&hevc_bitstream::NAL_TRAIL_R),
                    "frame {frame_idx} missing TRAIL_R P-slice: {types:?}"
                );
            }
            stream.extend_from_slice(&nal);
        }

        if let Ok(dump_path) = std::env::var("VAAPI_DUMP_HEVC")
            && !dump_path.is_empty()
        {
            let _ = std::fs::write(dump_path, &stream);
        }
    }

    #[test]
    fn coded_buffer_status_flags_detect_corruption_and_overflow() {
        assert_eq!(coded_buffer_status_error(0), None);
        assert_eq!(coded_buffer_status_error(20), None);
        assert!(coded_buffer_status_error(VA_CODED_BUF_STATUS_BAD_BITSTREAM).is_some());
        assert!(coded_buffer_status_error(VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK).is_some());
        assert!(coded_buffer_status_error(VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW).is_some());
    }
}
