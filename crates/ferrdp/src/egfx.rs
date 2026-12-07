// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer, QoeMetrics};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::{
    EgfxServerMessage, GfxDvcBridge, GfxServerFactory, GfxServerHandle, PixelFormat, ServerEvent,
    ServerEventSender,
};
use ironrdp_svc::ChannelFlags;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile,
    RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use pixel_simd::{
    ContentRect, ScaleMap, convert_scaled_rgba_to_full_range_i420,
    convert_scaled_rgba_to_full_range_nv12,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use vaapi_h264::{VaapiEncoderConfig, VaapiH264Encoder, VaapiRateControl};

use crate::video::compute_letterbox_rect;

/// Event-driven wakeup signals sent from the EGFX DVC handler to the `PipeWire` capture loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgfxWakeEvent {
    /// EGFX capability negotiation completed (or reset on re-advertisement).
    Ready,
    /// Client acknowledged a frame, freeing in-flight capacity.
    FrameAcked,
}

/// Outcome of attempting to submit a desktop frame through the EGFX H.264 pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Frame was encoded and sent over EGFX.
    Sent,
    /// EGFX owns the display, but is waiting for capability negotiation or backpressure ACK.
    Deferred,
    /// Client negotiated EGFX without H.264 AVC420; fall back to legacy bitmap/RFX updates.
    FallbackToBitmap,
}

/// Thread-safe callback invoked when EGFX transitions to ready or receives a frame ACK.
type WakeCallback = Arc<dyn Fn(EgfxWakeEvent) + Send + Sync>;

/// Shared handle connecting `FerrdpGfxFactory` (per-connection EGFX DVC server)
/// with the `PipeWire` video capture loop so frames can be encoded to H.264 AVC420
/// and pushed proactively over `ServerEvent::Egfx`.
#[derive(Clone)]
pub struct SharedEgfxState {
    /// Synchronized mutable slot holding the DVC server handle, event sender, and active surface.
    inner: Arc<Mutex<EgfxSlot>>,
    /// Lock-free readiness flag flipped when EGFX capability negotiation completes.
    egfx_ready: Arc<AtomicBool>,
    /// Total frame acknowledgements received from the client on this connection.
    acked_frames: Arc<AtomicU64>,
}

/// Mutable state synchronized inside [`SharedEgfxState`].
struct EgfxSlot {
    /// Shared `ironrdp-egfx` server handle attached to the active DVC channel.
    server: Option<GfxServerHandle>,
    /// Server event channel used to push encoded DVC PDUs into `ironrdp-server`.
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Optional lock-free wakeup callback into the `PipeWire` capture thread.
    wake: Option<WakeCallback>,
    /// Active EGFX surface identifier mapped to the primary monitor.
    surface_id: Option<u16>,
    /// Encoded dimensions `(width, height)` of the currently mapped EGFX surface.
    surface_size: (u16, u16),
}

impl SharedEgfxState {
    /// Creates an unattached [`SharedEgfxState`] for a new connection.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(EgfxSlot {
                server: None,
                sender: None,
                wake: None,
                surface_id: None,
                surface_size: (0, 0),
            })),
            egfx_ready: Arc::new(AtomicBool::new(false)),
            acked_frames: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns `true` after the client and server have negotiated EGFX capabilities.
    pub fn is_ready(&self) -> bool {
        self.egfx_ready.load(Ordering::Acquire)
    }

    /// Registers a wake callback invoked whenever EGFX becomes ready or receives a frame ACK.
    pub fn set_wake_callback(&self, wake: Option<WakeCallback>) {
        if let Ok(mut slot) = self.inner.lock() {
            slot.wake = wake;
        }
    }

    /// Invokes the registered wake callback after releasing the internal slot lock.
    fn notify(&self, event: EgfxWakeEvent) {
        let cb = self.inner.lock().ok().and_then(|slot| slot.wake.clone());
        if let Some(wake) = cb {
            wake(event);
        }
    }

    /// Clears tracked surface dimensions so the next frame sends `ResetGraphics` + `CreateSurface`.
    fn reset_surface_state(&self) {
        self.acked_frames.store(0, Ordering::Release);
        if let Ok(mut slot) = self.inner.lock() {
            slot.surface_id = None;
            slot.surface_size = (0, 0);
        }
    }

    /// Stores the `ironrdp-server` event sender for outgoing EGFX DVC messages.
    fn set_sender(&self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if let Ok(mut slot) = self.inner.lock() {
            slot.sender = Some(sender);
        }
    }

    /// Attaches a fresh `GfxServerHandle` and clears readiness/surface state for a new channel.
    fn attach_server(&self, handle: GfxServerHandle) {
        self.egfx_ready.store(false, Ordering::Release);
        self.acked_frames.store(0, Ordering::Release);
        if let Ok(mut slot) = self.inner.lock() {
            slot.server = Some(handle);
            slot.surface_id = None;
            slot.surface_size = (0, 0);
        }
    }
}

/// Factory registered via `RdpServer::builder().with_gfx_factory(...)`.
pub struct FerrdpGfxFactory {
    /// Shared EGFX pipeline state bridged between the DVC channel and video thread.
    shared: SharedEgfxState,
}

impl FerrdpGfxFactory {
    /// Creates a new EGFX factory backed by `shared`.
    pub const fn new(shared: SharedEgfxState) -> Self {
        Self { shared }
    }
}

impl ServerEventSender for FerrdpGfxFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.shared.set_sender(sender);
    }
}

impl GfxServerFactory for FerrdpGfxFactory {
    fn build_gfx_handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(FerrdpGfxHandler {
            shared: self.shared.clone(),
        })
    }

    fn build_server_with_handle(&self) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let handler = self.build_gfx_handler();
        let server = GraphicsPipelineServer::new(handler);
        let handle = Arc::new(Mutex::new(server));
        self.shared.attach_server(Arc::clone(&handle));
        Some((GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

/// Per-connection `ironrdp-egfx` callback handler updating [`SharedEgfxState`].
struct FerrdpGfxHandler {
    /// Shared EGFX pipeline state for this connection.
    shared: SharedEgfxState,
}

impl GraphicsPipelineHandler for FerrdpGfxHandler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        let parsed: Vec<_> = pdu
            .0
            .iter()
            .filter_map(|c| c.parsed().ok().flatten())
            .collect();
        debug!(count = pdu.0.len(), caps = ?parsed, "EGFX client advertised capabilities");
    }

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        // Clear surface state on initial setup and on capability re-advertisement so
        // the next submission sends ResetGraphics + CreateSurface + MapSurfaceToOutput + IDR.
        self.shared.reset_surface_state();
        info!(?negotiated, "EGFX Graphics Pipeline ready (H.264 AVC420)");
        self.shared.egfx_ready.store(true, Ordering::Release);
        self.shared.notify(EgfxWakeEvent::Ready);
    }

    fn on_frame_ack(&mut self, frame_id: u32, queue_depth: u32, total_frames_decoded: u32) {
        let prev = self.shared.acked_frames.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            info!(
                frame_id,
                queue_depth, total_frames_decoded, "Client acknowledged first EGFX H.264 frame"
            );
        } else {
            debug!(
                frame_id,
                queue_depth, total_frames_decoded, "EGFX FrameAcknowledge"
            );
        }
        self.shared.notify(EgfxWakeEvent::FrameAcked);
    }

    fn on_qoe_metrics(&mut self, metrics: QoeMetrics) {
        debug!(?metrics, "EGFX QoE metrics");
    }

    fn on_close(&mut self) {
        debug!("EGFX Graphics Pipeline closed");
        self.shared.egfx_ready.store(false, Ordering::Release);
        self.shared.reset_surface_state();
    }
}

/// Borrowed raw 32-bit desktop frame passed directly from `PipeWire` capture into EGFX.
pub struct RawVideoFrame<'a> {
    /// Captured `PipeWire` source frame width in pixels.
    pub src_width: u16,
    /// Captured `PipeWire` source frame height in pixels.
    pub src_height: u16,
    /// Client-negotiated target output width in pixels.
    pub dst_width: u16,
    /// Client-negotiated target output height in pixels.
    pub dst_height: u16,
    /// Source pixel layout (`BgrX32`, `BgrA32`, `RgbX32`, or `RgbA32`).
    pub pixel_format: PixelFormat,
    /// Mapped source pixel bytes covering at least `stride * src_height`.
    pub bytes: &'a [u8],
    /// Source row stride in bytes.
    pub stride: usize,
}

/// Active H.264 encoder implementation (hardware VA-API preferred, `OpenH264` fallback).
enum H264EncoderBackend {
    /// Hardware-accelerated VA-API Constrained Baseline H.264 encoder (NV12 input).
    Vaapi(Box<VaapiH264Encoder>),
    /// Software `OpenH264` Baseline encoder (planar I420 input).
    OpenH264(Box<Encoder>),
}

/// Encodes raw BGRA/RGBA desktop frames to H.264 Annex-B bitstreams (preferring VA-API
/// hardware encoding with automatic `OpenH264` fallback) and submits them over
/// `ironrdp-egfx` (`AVC420`) when a client has negotiated EGFX.
pub struct EgfxH264Submitter {
    /// Shared EGFX state linking this submitter to the active DVC server.
    shared: SharedEgfxState,
    /// Clamped video quality (`0..=100`) mapped to bitrate and quantization parameter.
    quality: u8,
    /// Disables VA-API probing (from `FERRDP_DISABLE_VAAPI` or after a runtime VA-API error).
    vaapi_disabled: bool,
    /// Lazily initialized H.264 encoder backend recreated on resolution changes.
    encoder: Option<H264EncoderBackend>,
    /// Dimensions `(width, height)` currently configured on `encoder`.
    encoded_size: (u16, u16),
    /// Cached scaling and letterboxing coordinate lookup tables.
    scale_map: ScaleMap,
    /// 128-bit fingerprint of the last encoded YUV frame for duplicate-frame skipping.
    last_frame_hash: Option<(u64, u64)>,
    /// Set when an encoded H.264 frame could not be transmitted so the next frame forces an IDR.
    force_next_keyframe: bool,
    /// Reusable full-range Y plane buffer shared by both VA-API (NV12) and `OpenH264` (I420).
    y_plane: Vec<u8>,
    /// Reusable interleaved UV plane buffer used by the VA-API NV12 backend.
    uv_plane: Vec<u8>,
    /// Reusable subsampled U plane buffer used by the `OpenH264` I420 backend.
    u_plane: Vec<u8>,
    /// Reusable subsampled V plane buffer used by the `OpenH264` I420 backend.
    v_plane: Vec<u8>,
}

/// Pre-flight EGFX channel and surface state prepared ahead of H.264 encoding.
struct PreparedSubmission {
    /// Shared `ironrdp-egfx` server handle.
    gfx_handle: GfxServerHandle,
    /// Server event channel for sending DVC messages.
    sender: mpsc::UnboundedSender<ServerEvent>,
    /// Active EGFX DVC channel identifier.
    channel_id: u32,
    /// Mapped EGFX surface identifier.
    surface_id: u16,
    /// Whether the upcoming frame must force an IDR keyframe.
    needs_keyframe: bool,
}

impl EgfxH264Submitter {
    /// Creates a new H.264 submitter bound to `shared` with target `quality` (`0..=100`).
    ///
    /// Probes VA-API hardware encoding automatically unless `FERRDP_DISABLE_VAAPI` is set.
    pub fn new(shared: SharedEgfxState, quality: u8) -> Self {
        let disable_env = std::env::var("FERRDP_DISABLE_VAAPI").is_ok_and(|val| {
            let trimmed = val.trim();
            trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
        });
        Self::new_with_vaapi(shared, quality, !disable_env)
    }

    /// Creates a new H.264 submitter with explicit control over whether VA-API is enabled.
    fn new_with_vaapi(shared: SharedEgfxState, quality: u8, enable_vaapi: bool) -> Self {
        Self {
            shared,
            quality: quality.min(100),
            vaapi_disabled: !enable_vaapi,
            encoder: None,
            encoded_size: (0, 0),
            scale_map: ScaleMap::default(),
            last_frame_hash: None,
            force_next_keyframe: false,
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
            u_plane: Vec::new(),
            v_plane: Vec::new(),
        }
    }

    /// Returns a short identifier for the currently active H.264 encoder backend.
    const fn backend_name(&self) -> &'static str {
        match self.encoder {
            Some(H264EncoderBackend::Vaapi(_)) => "vaapi",
            Some(H264EncoderBackend::OpenH264(_)) => "openh264",
            None => "uninitialized",
        }
    }

    /// Registers or clears the lock-free wake callback on the underlying [`SharedEgfxState`].
    pub fn set_wake_callback(&self, wake: Option<WakeCallback>) {
        self.shared.set_wake_callback(wake);
    }

    /// Checks EGFX readiness, updates BDP pacing, ensures the mapped surface matches
    /// `(enc_w, enc_h)`, and flushes any surface-creation PDUs ahead of the H.264 frame.
    fn prepare_submission(
        &self,
        enc_w: u16,
        enc_h: u16,
    ) -> std::result::Result<PreparedSubmission, SubmitOutcome> {
        let (gfx_handle, sender, mut surface_id, prev_size) = {
            let Ok(slot) = self.shared.inner.lock() else {
                return Err(SubmitOutcome::Deferred);
            };
            let (Some(srv), Some(tx)) = (slot.server.clone(), slot.sender.clone()) else {
                return Err(SubmitOutcome::Deferred);
            };
            (srv, tx, slot.surface_id, slot.surface_size)
        };

        let (channel_id, needs_keyframe, setup_dvc_messages) = {
            let Ok(mut gfx) = gfx_handle.lock() else {
                return Err(SubmitOutcome::Deferred);
            };
            if !gfx.is_ready() {
                return Err(SubmitOutcome::Deferred);
            }
            if !gfx.supports_avc420() {
                return Err(SubmitOutcome::FallbackToBitmap);
            }
            let Some(cid) = gfx.channel_id() else {
                return Err(SubmitOutcome::Deferred);
            };

            // Skip the very first sample because frame 0 includes client decoder cold-start latency.
            if let Some(qoe) = gfx.qoe_snapshot()
                && qoe.total_rtt_samples >= 2
            {
                gfx.set_max_frames_in_flight(compute_bdp_window(qoe.avg_rtt_ms));
            }

            if gfx.should_backpressure() {
                return Err(SubmitOutcome::Deferred);
            }

            let mut keyframe = false;
            let mut setup_msgs = Vec::new();
            if surface_id.is_none() || prev_size != (enc_w, enc_h) {
                let primary_monitor = Monitor {
                    left: 0,
                    top: 0,
                    right: i32::from(enc_w).saturating_sub(1),
                    bottom: i32::from(enc_h).saturating_sub(1),
                    flags: MonitorFlags::PRIMARY,
                };
                gfx.resize_with_monitors(enc_w, enc_h, vec![primary_monitor]);
                let Some(new_sid) = gfx.create_surface(enc_w, enc_h) else {
                    return Err(SubmitOutcome::Deferred);
                };
                gfx.map_surface_to_output(new_sid, 0, 0);
                // Flush ResetGraphics + CreateSurface + MapSurfaceToOutput ahead of the H.264 payload.
                setup_msgs = gfx.drain_output();
                surface_id = Some(new_sid);
                keyframe = true;

                if let Ok(mut slot) = self.shared.inner.lock() {
                    slot.surface_id = surface_id;
                    slot.surface_size = (enc_w, enc_h);
                }
            }
            (cid, keyframe, setup_msgs)
        };

        if !setup_dvc_messages.is_empty()
            && let Ok(messages) =
                encode_dvc_messages(channel_id, setup_dvc_messages, ChannelFlags::SHOW_PROTOCOL)
        {
            let _ = sender.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                messages,
            }));
        }

        let Some(sid) = surface_id else {
            return Err(SubmitOutcome::Deferred);
        };

        Ok(PreparedSubmission {
            gfx_handle,
            sender,
            channel_id,
            surface_id: sid,
            needs_keyframe,
        })
    }

    /// Submits a raw desktop frame over EGFX H.264 AVC420, fusing scaling, letterboxing,
    /// and BGRA-to-YUV420 conversion directly into the encoder planes.
    ///
    /// While EGFX is negotiating or backpressured, returns [`SubmitOutcome::Deferred`] so
    /// the caller never interleaves legacy `FastPath` bitmaps with EGFX startup.
    pub fn submit_frame(&mut self, frame: &RawVideoFrame<'_>, timestamp_ms: u32) -> SubmitOutcome {
        if !self.shared.is_ready() {
            return SubmitOutcome::Deferred;
        }

        // H.264 4:2:0 requires even dimensions >= 2x2.
        let enc_w = frame.dst_width & !1;
        let enc_h = frame.dst_height & !1;
        if enc_w < 2 || enc_h < 2 {
            return SubmitOutcome::FallbackToBitmap;
        }

        let prep = match self.prepare_submission(enc_w, enc_h) {
            Ok(prep) => prep,
            Err(outcome) => return outcome,
        };

        let force_keyframe = prep.needs_keyframe || self.force_next_keyframe;
        let h264_bytes = match self.encode_frame_h264(frame, enc_w, enc_h, force_keyframe) {
            Ok(Some(bytes)) if !bytes.is_empty() => bytes,
            Ok(None) => return SubmitOutcome::Sent,
            Ok(_) => return SubmitOutcome::Deferred,
            Err(err) => {
                warn!(error = %err, "H.264 frame encoding failed; falling back to bitmap");
                return SubmitOutcome::FallbackToBitmap;
            }
        };

        let region = Avc420Region::full_frame(enc_w, enc_h, quality_to_qp(self.quality));
        let dvc_messages = {
            let Ok(mut gfx) = prep.gfx_handle.lock() else {
                self.force_next_keyframe = true;
                self.last_frame_hash = None;
                return SubmitOutcome::Deferred;
            };
            if !gfx.is_ready() || !gfx.supports_avc420() {
                self.force_next_keyframe = true;
                self.last_frame_hash = None;
                return SubmitOutcome::Deferred;
            }
            if gfx
                .send_avc420_frame(prep.surface_id, &h264_bytes, &[region], timestamp_ms)
                .is_none()
            {
                self.force_next_keyframe = true;
                self.last_frame_hash = None;
                return SubmitOutcome::Deferred;
            }
            gfx.drain_output()
        };

        if dvc_messages.is_empty() {
            self.force_next_keyframe = true;
            self.last_frame_hash = None;
            return SubmitOutcome::Deferred;
        }

        match encode_dvc_messages(prep.channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL) {
            Ok(messages) => {
                self.force_next_keyframe = false;
                if force_keyframe {
                    info!(
                        backend = self.backend_name(),
                        surface_id = prep.surface_id,
                        width = enc_w,
                        height = enc_h,
                        bytes = h264_bytes.len(),
                        "Sent H.264 EGFX keyframe"
                    );
                }
                let _ = prep
                    .sender
                    .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                        messages,
                    }));
                SubmitOutcome::Sent
            }
            Err(err) => {
                warn!(error = %err, "Failed encoding EGFX DVC messages");
                SubmitOutcome::FallbackToBitmap
            }
        }
    }

    /// Ensures the active H.264 encoder (VA-API hardware preferred, `OpenH264` fallback)
    /// and reusable YUV plane buffers match `(enc_w, enc_h)`.
    fn ensure_encoder(&mut self, enc_w: u16, enc_h: u16) -> Result<()> {
        if self.encoder.is_some() && self.encoded_size == (enc_w, enc_h) {
            return Ok(());
        }

        let w = usize::from(enc_w);
        let h = usize::from(enc_h);

        if !self.vaapi_disabled && enc_w >= 16 && enc_h >= 16 {
            let qp = quality_to_qp(self.quality);
            let cfg = VaapiEncoderConfig {
                width: enc_w,
                height: enc_h,
                fps: 60,
                qp,
                bitrate_bps: quality_to_bitrate_bps(self.quality),
                rate_control: VaapiRateControl::Cqp,
            };
            match VaapiH264Encoder::new(cfg) {
                Ok(vaapi) => {
                    let info = vaapi.info().clone();
                    info!(
                        device = %info.device_path,
                        vendor = %info.vendor,
                        width = enc_w,
                        height = enc_h,
                        qp,
                        "Initialized VA-API hardware H.264 encoder"
                    );
                    self.encoder = Some(H264EncoderBackend::Vaapi(Box::new(vaapi)));
                    self.encoded_size = (enc_w, enc_h);
                    self.last_frame_hash = None;
                    self.y_plane.resize(w.saturating_mul(h), 0);
                    self.uv_plane.resize(w.saturating_mul(h / 2), 128);
                    self.u_plane.clear();
                    self.u_plane.shrink_to_fit();
                    self.v_plane.clear();
                    self.v_plane.shrink_to_fit();
                    return Ok(());
                }
                Err(err) => {
                    info!(
                        reason = %err,
                        "VA-API H.264 encoder unavailable; falling back to OpenH264 software encoder"
                    );
                }
            }
        }

        self.init_openh264_encoder(enc_w, enc_h)
    }

    /// Initializes the `OpenH264` software fallback encoder and planar I420 buffers.
    fn init_openh264_encoder(&mut self, enc_w: u16, enc_h: u16) -> Result<()> {
        // Use strict H.264 Baseline Profile with full-range BT.709 VUI (matching KDE
        // KRdp's H264Baseline + ColorRange::Full), low complexity for minimal CPU usage,
        // and infinite GOP (0) since RDP runs over lossless TCP.
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(quality_to_bitrate_bps(self.quality)))
            .max_frame_rate(FrameRate::from_hz(60.0))
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bufferbased)
            .profile(Profile::Baseline)
            .level(Level::Level_5_1)
            .vui(VuiConfig::bt709_full())
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            .complexity(Complexity::Low)
            .long_term_reference(false)
            .adaptive_quantization(false)
            .background_detection(false)
            .skip_frames(false)
            .debug(false);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("initializing OpenH264 encoder")?;
        self.encoder = Some(H264EncoderBackend::OpenH264(Box::new(encoder)));
        self.encoded_size = (enc_w, enc_h);
        self.last_frame_hash = None;
        let w = usize::from(enc_w);
        let h = usize::from(enc_h);
        let chroma_len = (w / 2).saturating_mul(h / 2);
        self.y_plane.resize(w.saturating_mul(h), 0);
        self.u_plane.resize(chroma_len, 128);
        self.v_plane.resize(chroma_len, 128);
        self.uv_plane.clear();
        self.uv_plane.shrink_to_fit();
        Ok(())
    }

    /// Scales, letterboxes, and converts `frame` to full-range BT.709 NV12 (for VA-API)
    /// or I420 (for `OpenH264`) and encodes an H.264 Annex-B bitstream, returning `Ok(None)`
    /// when the frame is unchanged.
    fn encode_frame_h264(
        &mut self,
        frame: &RawVideoFrame<'_>,
        enc_w: u16,
        enc_h: u16,
        force_keyframe: bool,
    ) -> Result<Option<Vec<u8>>> {
        self.ensure_encoder(enc_w, enc_h)?;

        let src_w = usize::from(frame.src_width);
        let src_h = usize::from(frame.src_height);
        let w = usize::from(enc_w);
        let h = usize::from(enc_h);
        let is_bgra = matches!(
            frame.pixel_format,
            PixelFormat::BgrX32 | PixelFormat::BgrA32
        );
        let vp = compute_letterbox_rect(src_w, src_h, w, h);
        self.scale_map.update(
            src_w,
            src_h,
            w,
            h,
            frame.stride,
            ContentRect {
                x: vp.x,
                y: vp.y,
                width: vp.width,
                height: vp.height,
            },
        );

        let using_vaapi = matches!(self.encoder, Some(H264EncoderBackend::Vaapi(_)));
        if using_vaapi {
            convert_scaled_rgba_to_full_range_nv12(
                frame.bytes,
                src_w,
                src_h,
                frame.stride,
                w,
                h,
                is_bgra,
                &self.scale_map,
                &mut self.y_plane,
                &mut self.uv_plane,
            )
            .map_err(|err| anyhow::anyhow!(err))?;

            let frame_hash = fingerprint_slices(&[&self.y_plane, &self.uv_plane]);
            if !force_keyframe && self.last_frame_hash == Some(frame_hash) {
                return Ok(None);
            }

            if let Some(H264EncoderBackend::Vaapi(vaapi)) = self.encoder.as_mut() {
                match vaapi.encode_nv12(&self.y_plane, &self.uv_plane, force_keyframe) {
                    Ok(bytes) => {
                        self.last_frame_hash = Some(frame_hash);
                        return Ok(Some(bytes));
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            "VA-API H.264 encode failed; hot-falling back to OpenH264"
                        );
                        self.vaapi_disabled = true;
                        self.encoder = None;
                        self.init_openh264_encoder(enc_w, enc_h)?;
                        return self.encode_openh264_from_raw(frame, enc_w, enc_h, true);
                    }
                }
            }
        }

        self.encode_openh264_from_raw(frame, enc_w, enc_h, force_keyframe)
    }

    /// Converts `frame` to planar I420 and encodes it using `OpenH264`.
    fn encode_openh264_from_raw(
        &mut self,
        frame: &RawVideoFrame<'_>,
        enc_w: u16,
        enc_h: u16,
        force_keyframe: bool,
    ) -> Result<Option<Vec<u8>>> {
        let src_w = usize::from(frame.src_width);
        let src_h = usize::from(frame.src_height);
        let w = usize::from(enc_w);
        let h = usize::from(enc_h);
        let is_bgra = matches!(
            frame.pixel_format,
            PixelFormat::BgrX32 | PixelFormat::BgrA32
        );
        convert_scaled_rgba_to_full_range_i420(
            frame.bytes,
            src_w,
            src_h,
            frame.stride,
            w,
            h,
            is_bgra,
            &self.scale_map,
            &mut self.y_plane,
            &mut self.u_plane,
            &mut self.v_plane,
        )
        .map_err(|err| anyhow::anyhow!(err))?;

        let frame_hash = fingerprint_slices(&[&self.y_plane, &self.u_plane, &self.v_plane]);
        if !force_keyframe && self.last_frame_hash == Some(frame_hash) {
            return Ok(None);
        }

        let yuv = YUVSlices::new(
            (&self.y_plane, &self.u_plane, &self.v_plane),
            (w, h),
            (w, w / 2, w / 2),
        );

        let Some(H264EncoderBackend::OpenH264(encoder)) = self.encoder.as_mut() else {
            anyhow::bail!("missing OpenH264 encoder");
        };
        if force_keyframe {
            encoder.force_intra_frame();
        }
        let bitstream = encoder.encode(&yuv).context("encoding H.264 frame")?;
        self.last_frame_hash = Some(frame_hash);
        Ok(Some(bitstream.to_vec()))
    }
}

/// Computes a fast 128-bit fingerprint across the given YUV plane slices using 4 parallel
/// `u64` lanes (32 bytes per iteration) so LLVM can auto-vectorize duplicate-frame checks
/// without holding a duplicate multi-megabyte frame buffer in RAM.
fn fingerprint_slices(slices: &[&[u8]]) -> (u64, u64) {
    const P1: u64 = 0x9e37_79b1_85eb_ca87;
    const P2: u64 = 0xc2b2_ae3d_27d4_eb4f;

    let mut acc = [
        0xcbf2_9ce4_8422_2325u64,
        0x8422_2325_cbf2_9ce4u64,
        0x243f_6a88_85a3_08d3u64,
        0x1319_8a2e_0370_7344u64,
    ];

    for &slice in slices {
        let (blocks, rem) = slice.as_chunks::<32>();
        for block in blocks {
            let [b0, b1, b2, b3] = block.as_chunks::<8>().0 else {
                continue;
            };
            let w0 = u64::from_le_bytes(*b0);
            let w1 = u64::from_le_bytes(*b1);
            let w2 = u64::from_le_bytes(*b2);
            let w3 = u64::from_le_bytes(*b3);
            acc[0] = acc[0]
                .wrapping_add(w0.wrapping_mul(P2))
                .rotate_left(31)
                .wrapping_mul(P1);
            acc[1] = acc[1]
                .wrapping_add(w1.wrapping_mul(P2))
                .rotate_left(31)
                .wrapping_mul(P1);
            acc[2] = acc[2]
                .wrapping_add(w2.wrapping_mul(P2))
                .rotate_left(31)
                .wrapping_mul(P1);
            acc[3] = acc[3]
                .wrapping_add(w3.wrapping_mul(P2))
                .rotate_left(31)
                .wrapping_mul(P1);
        }
        let (words, tail) = rem.as_chunks::<8>();
        for &word_bytes in words {
            let w = u64::from_le_bytes(word_bytes);
            acc[0] = (acc[0] ^ w).wrapping_mul(P1).rotate_left(27);
        }
        for &byte in tail {
            acc[1] = (acc[1] ^ u64::from(byte)).wrapping_mul(P2).rotate_left(11);
        }
    }

    let h1 = acc[0].rotate_left(1)
        ^ acc[1].rotate_left(7)
        ^ acc[2].rotate_left(12)
        ^ acc[3].rotate_left(18);
    let h2 =
        acc[0].wrapping_add(acc[2]).wrapping_mul(P1) ^ acc[1].wrapping_add(acc[3]).wrapping_mul(P2);
    (h1, h2)
}

/// Sizes the in-flight frame window from measured RTT (Bandwidth-Delay Product at 60 fps),
/// floored at 2 frames to avoid stop-and-wait stalls and capped at 6 frames to prevent
/// multi-hundred-millisecond interactive rubber-banding.
pub fn compute_bdp_window(avg_rtt_ms: f32) -> u32 {
    if !avg_rtt_ms.is_finite() || avg_rtt_ms <= 0.0 {
        return 2;
    }
    let bdp = avg_rtt_ms * 0.06;
    for frames in 2u16..=6 {
        if bdp <= f32::from(frames) {
            return u32::from(frames);
        }
    }
    6
}

/// Maps quality (0..=100) to an `OpenH264` target bitrate (1 Mbps .. 20 Mbps).
pub fn quality_to_bitrate_bps(quality: u8) -> u32 {
    let q = u32::from(quality.min(100));
    1_000_000u32.saturating_add(q.saturating_mul(190_000))
}

/// Maps quality (0..=100) to an H.264 quantization parameter (18 .. 40, lower = sharper).
pub fn quality_to_qp(quality: u8) -> u8 {
    let q = u16::from(quality.min(100));
    let delta = u8::try_from(q.saturating_mul(22) / 100).unwrap_or(22);
    40u8.saturating_sub(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_in_flight_window_from_measured_rtt() {
        assert_eq!(compute_bdp_window(0.0), 2);
        assert_eq!(compute_bdp_window(2.0), 2);
        assert_eq!(compute_bdp_window(40.0), 3);
        assert_eq!(compute_bdp_window(100.0), 6);
        assert_eq!(compute_bdp_window(500.0), 6);
    }

    #[test]
    fn maps_quality_to_bitrate_and_qp() {
        assert_eq!(quality_to_bitrate_bps(0), 1_000_000);
        assert_eq!(quality_to_bitrate_bps(100), 20_000_000);
        assert_eq!(quality_to_qp(0), 40);
        assert_eq!(quality_to_qp(100), 18);
    }

    #[test]
    fn full_range_yuv_preserves_black_and_white() {
        let mut y = vec![0u8; 4];
        let mut u = vec![0u8; 1];
        let mut v = vec![0u8; 1];
        let mut map = ScaleMap::default();
        map.update(
            2,
            2,
            2,
            2,
            8,
            ContentRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
        );
        let black = vec![0u8; 16];
        convert_scaled_rgba_to_full_range_i420(
            &black, 2, 2, 8, 2, 2, true, &map, &mut y, &mut u, &mut v,
        )
        .unwrap();
        assert_eq!(y, [0, 0, 0, 0]);
        assert_eq!(u, [128]);
        assert_eq!(v, [128]);

        let white = vec![255u8; 16];
        convert_scaled_rgba_to_full_range_i420(
            &white, 2, 2, 8, 2, 2, true, &map, &mut y, &mut u, &mut v,
        )
        .unwrap();
        assert_eq!(y, [255, 255, 255, 255]);
        assert_eq!(u, [128]);
        assert_eq!(v, [128]);

        let mut uv = vec![0u8; 2];
        convert_scaled_rgba_to_full_range_nv12(&black, 2, 2, 8, 2, 2, true, &map, &mut y, &mut uv)
            .unwrap();
        assert_eq!(y, [0, 0, 0, 0]);
        assert_eq!(uv, [128, 128]);

        convert_scaled_rgba_to_full_range_nv12(&white, 2, 2, 8, 2, 2, true, &map, &mut y, &mut uv)
            .unwrap();
        assert_eq!(y, [255, 255, 255, 255]);
        assert_eq!(uv, [128, 128]);
    }

    #[test]
    fn encodes_bgra_frame_to_annex_b_h264_and_skips_duplicates() {
        for enable_vaapi in [false, true] {
            let mut submitter =
                EgfxH264Submitter::new_with_vaapi(SharedEgfxState::new(), 75, enable_vaapi);
            let width = 64u16;
            let height = 64u16;
            let stride = usize::from(width) * 4;
            let mut frame = vec![0u8; stride * usize::from(height)];
            for (idx, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = u8::try_from(idx % 255).unwrap_or(0);
                px[1] = 128;
                px[2] = 64;
                px[3] = 255;
            }

            let raw = RawVideoFrame {
                src_width: width,
                src_height: height,
                dst_width: width,
                dst_height: height,
                pixel_format: PixelFormat::BgrX32,
                bytes: &frame,
                stride,
            };
            let encoded = submitter
                .encode_frame_h264(&raw, width, height, true)
                .expect("encoder should encode 64x64 frame")
                .expect("keyframe should emit bitstream");
            assert!(
                encoded.starts_with(&[0, 0, 0, 1]) || encoded.starts_with(&[0, 0, 1]),
                "expected Annex-B H.264 NAL start code"
            );
            // Identical non-keyframe should be skipped cleanly on both VA-API and OpenH264.
            assert_eq!(
                submitter
                    .encode_frame_h264(&raw, width, height, false)
                    .unwrap(),
                None
            );
        }
    }
}
