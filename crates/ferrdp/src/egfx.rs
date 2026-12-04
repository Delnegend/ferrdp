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
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile, RateControlMode,
    SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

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

/// Encodes raw BGRA/RGBA desktop frames to H.264 Annex-B bitstreams using `OpenH264`
/// and submits them over `ironrdp-egfx` (`AVC420`) when a client has negotiated EGFX.
pub struct EgfxH264Submitter {
    /// Shared EGFX state linking this submitter to the active DVC server.
    shared: SharedEgfxState,
    /// Clamped video quality (`0..=100`) mapped to bitrate and quantization parameter.
    quality: u8,
    /// Lazily initialized `OpenH264` encoder recreated on resolution changes.
    encoder: Option<Encoder>,
    /// Dimensions `(width, height)` currently configured on `encoder`.
    encoded_size: (u16, u16),
    /// Reusable full-range Y plane buffer.
    y_plane: Vec<u8>,
    /// Reusable subsampled U plane buffer.
    u_plane: Vec<u8>,
    /// Reusable subsampled V plane buffer.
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
    pub fn new(shared: SharedEgfxState, quality: u8) -> Self {
        Self {
            shared,
            quality: quality.min(100),
            encoder: None,
            encoded_size: (0, 0),
            y_plane: Vec::new(),
            u_plane: Vec::new(),
            v_plane: Vec::new(),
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

            if let Some(qoe) = gfx.qoe_snapshot()
                && qoe.total_rtt_samples > 0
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

    /// Submits a desktop frame over EGFX H.264 AVC420.
    ///
    /// While EGFX is negotiating or backpressured, returns [`SubmitOutcome::Deferred`] so
    /// the caller never interleaves legacy `FastPath` bitmaps with EGFX startup.
    pub fn submit_frame(
        &mut self,
        width: u16,
        height: u16,
        pixel_format: PixelFormat,
        frame_bytes: &[u8],
        stride: usize,
        timestamp_ms: u32,
    ) -> SubmitOutcome {
        if !self.shared.is_ready() {
            return SubmitOutcome::Deferred;
        }

        // H.264 4:2:0 requires even dimensions >= 2x2.
        let enc_w = width & !1;
        let enc_h = height & !1;
        if enc_w < 2 || enc_h < 2 {
            return SubmitOutcome::FallbackToBitmap;
        }

        let prep = match self.prepare_submission(enc_w, enc_h) {
            Ok(prep) => prep,
            Err(outcome) => return outcome,
        };

        let h264_bytes = match self.encode_frame_h264(
            enc_w,
            enc_h,
            pixel_format,
            frame_bytes,
            stride,
            prep.needs_keyframe,
        ) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => return SubmitOutcome::Deferred,
            Err(err) => {
                warn!(error = %err, "OpenH264 frame encoding failed; falling back to bitmap");
                return SubmitOutcome::FallbackToBitmap;
            }
        };

        let region = Avc420Region::full_frame(enc_w, enc_h, quality_to_qp(self.quality));
        let dvc_messages = {
            let Ok(mut gfx) = prep.gfx_handle.lock() else {
                return SubmitOutcome::Deferred;
            };
            if !gfx.is_ready() || !gfx.supports_avc420() {
                return SubmitOutcome::Deferred;
            }
            if gfx
                .send_avc420_frame(prep.surface_id, &h264_bytes, &[region], timestamp_ms)
                .is_none()
            {
                return SubmitOutcome::Deferred;
            }
            gfx.drain_output()
        };

        if dvc_messages.is_empty() {
            return SubmitOutcome::Deferred;
        }

        match encode_dvc_messages(prep.channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL) {
            Ok(messages) => {
                if prep.needs_keyframe {
                    info!(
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

    /// Converts `frame_bytes` to full-range BT.709 YUV420 and encodes an H.264 Annex-B bitstream.
    fn encode_frame_h264(
        &mut self,
        width: u16,
        height: u16,
        pixel_format: PixelFormat,
        frame_bytes: &[u8],
        stride: usize,
        force_keyframe: bool,
    ) -> Result<Vec<u8>> {
        if self.encoder.is_none() || self.encoded_size != (width, height) {
            // Use strict H.264 Baseline Profile with full-range BT.709 VUI (matching KDE
            // KRdp's H264Baseline + ColorRange::Full) so Windows Media Foundation / DXVA
            // decoders in mstsc and Windows App decode frames reliably without washout.
            let config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(quality_to_bitrate_bps(self.quality)))
                .max_frame_rate(FrameRate::from_hz(60.0))
                .usage_type(UsageType::CameraVideoRealTime)
                .rate_control_mode(RateControlMode::Bufferbased)
                .profile(Profile::Baseline)
                .level(Level::Level_5_1)
                .vui(VuiConfig::bt709_full())
                .sps_pps_strategy(SpsPpsStrategy::ConstantId)
                .intra_frame_period(IntraFramePeriod::from_num_frames(60))
                .long_term_reference(false)
                .adaptive_quantization(false)
                .background_detection(false)
                .skip_frames(false)
                .debug(false);
            let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
                .context("initializing OpenH264 encoder")?;
            self.encoder = Some(encoder);
            self.encoded_size = (width, height);
            let w = usize::from(width);
            let h = usize::from(height);
            let chroma_len = (w / 2).saturating_mul(h / 2);
            self.y_plane.resize(w.saturating_mul(h), 0);
            self.u_plane.resize(chroma_len, 128);
            self.v_plane.resize(chroma_len, 128);
        }

        let w = usize::from(width);
        let h = usize::from(height);
        let is_bgra = matches!(pixel_format, PixelFormat::BgrX32 | PixelFormat::BgrA32);
        convert_rgba_to_full_range_yuv420(
            frame_bytes,
            w,
            h,
            stride,
            is_bgra,
            &mut self.y_plane,
            &mut self.u_plane,
            &mut self.v_plane,
        )?;

        let yuv = YUVSlices::new(
            (&self.y_plane, &self.u_plane, &self.v_plane),
            (w, h),
            (w, w / 2, w / 2),
        );

        let encoder = self.encoder.as_mut().context("missing OpenH264 encoder")?;
        if force_keyframe {
            encoder.force_intra_frame();
        }
        let bitstream = encoder.encode(&yuv).context("encoding H.264 frame")?;
        Ok(bitstream.to_vec())
    }
}

/// Extracts `(r, g, b)` channels as `i32` from a 4-byte BGRA or RGBA pixel.
#[inline]
fn extract_rgb(px: &[u8], is_bgra: bool) -> (i32, i32, i32) {
    let [c0, c1, c2, _] = px else {
        return (0, 0, 0);
    };
    if is_bgra {
        (i32::from(*c2), i32::from(*c1), i32::from(*c0))
    } else {
        (i32::from(*c0), i32::from(*c1), i32::from(*c2))
    }
}

/// Converts a 32-bit BGRA/RGBA frame directly into full-range (0..=255) BT.709 YUV420
/// planes as required by MS-RDPEGFX AVC420 (preventing limited-range 16..235 washout).
#[allow(clippy::too_many_arguments)]
fn convert_rgba_to_full_range_yuv420(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    is_bgra: bool,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) -> Result<()> {
    let row_bytes = width.saturating_mul(4);
    let half_w = width / 2;
    let half_h = height / 2;
    if stride < row_bytes
        || src.len() < stride.saturating_mul(height)
        || y_plane.len() < width.saturating_mul(height)
        || u_plane.len() < half_w.saturating_mul(half_h)
        || v_plane.len() < half_w.saturating_mul(half_h)
    {
        anyhow::bail!("video frame or YUV plane shorter than expected dimensions");
    }

    let y_pair_len = width.saturating_mul(2);
    for (by, ((y_pair, u_row), v_row)) in y_plane
        .chunks_exact_mut(y_pair_len)
        .zip(u_plane.chunks_exact_mut(half_w))
        .zip(v_plane.chunks_exact_mut(half_w))
        .take(half_h)
        .enumerate()
    {
        let y0 = by.saturating_mul(2);
        let y1 = y0.saturating_add(1);
        let row0_start = y0.saturating_mul(stride);
        let row1_start = y1.saturating_mul(stride);
        let Some(src_row0) = src.get(row0_start..row0_start.saturating_add(row_bytes)) else {
            anyhow::bail!("source row 0 out of bounds");
        };
        let Some(src_row1) = src.get(row1_start..row1_start.saturating_add(row_bytes)) else {
            anyhow::bail!("source row 1 out of bounds");
        };
        let (y_row0, y_row1) = y_pair.split_at_mut(width);

        for (((((s0, s1), y0_out), y1_out), u_out), v_out) in src_row0
            .as_chunks::<8>()
            .0
            .iter()
            .zip(src_row1.as_chunks::<8>().0.iter())
            .zip(y_row0.as_chunks_mut::<2>().0.iter_mut())
            .zip(y_row1.as_chunks_mut::<2>().0.iter_mut())
            .zip(u_row.iter_mut())
            .zip(v_row.iter_mut())
        {
            let (Some(p00), Some(p01), Some(p10), Some(p11)) =
                (s0.get(0..4), s0.get(4..8), s1.get(0..4), s1.get(4..8))
            else {
                continue;
            };
            let (r00, g00, b00) = extract_rgb(p00, is_bgra);
            let (r01, g01, b01) = extract_rgb(p01, is_bgra);
            let (r10, g10, b10) = extract_rgb(p10, is_bgra);
            let (r11, g11, b11) = extract_rgb(p11, is_bgra);

            *y0_out = [
                rgb_to_y_full_bt709(r00, g00, b00),
                rgb_to_y_full_bt709(r01, g01, b01),
            ];
            *y1_out = [
                rgb_to_y_full_bt709(r10, g10, b10),
                rgb_to_y_full_bt709(r11, g11, b11),
            ];

            let r_avg = r00
                .saturating_add(r01)
                .saturating_add(r10)
                .saturating_add(r11)
                .saturating_add(2)
                >> 2;
            let g_avg = g00
                .saturating_add(g01)
                .saturating_add(g10)
                .saturating_add(g11)
                .saturating_add(2)
                >> 2;
            let b_avg = b00
                .saturating_add(b01)
                .saturating_add(b10)
                .saturating_add(b11)
                .saturating_add(2)
                >> 2;

            let u_val = (-29i32)
                .saturating_mul(r_avg)
                .saturating_sub(99i32.saturating_mul(g_avg))
                .saturating_add(128i32.saturating_mul(b_avg))
                .saturating_add(128)
                >> 8;
            let v_val = 128i32
                .saturating_mul(r_avg)
                .saturating_sub(116i32.saturating_mul(g_avg))
                .saturating_sub(12i32.saturating_mul(b_avg))
                .saturating_add(128)
                >> 8;

            *u_out = u8::try_from(u_val.saturating_add(128).clamp(0, 255)).unwrap_or(128);
            *v_out = u8::try_from(v_val.saturating_add(128).clamp(0, 255)).unwrap_or(128);
        }
    }

    Ok(())
}

/// Computes full-range BT.709 luma `Y` (`0..=255`) from 8-bit RGB channels.
#[inline]
fn rgb_to_y_full_bt709(r: i32, g: i32, b: i32) -> u8 {
    let y = 54i32
        .saturating_mul(r)
        .saturating_add(183i32.saturating_mul(g))
        .saturating_add(19i32.saturating_mul(b))
        .saturating_add(128)
        >> 8;
    u8::try_from(y.clamp(0, 255)).unwrap_or(0)
}

/// Sizes the in-flight frame window from measured RTT (Bandwidth-Delay Product at 60 fps),
/// floored at 2 frames to avoid stop-and-wait stalls and capped at 16 frames.
pub fn compute_bdp_window(avg_rtt_ms: f32) -> u32 {
    if !avg_rtt_ms.is_finite() || avg_rtt_ms <= 0.0 {
        return 2;
    }
    let bdp = avg_rtt_ms * 0.06;
    for frames in 2u16..=16 {
        if bdp <= f32::from(frames) {
            return u32::from(frames);
        }
    }
    16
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
        assert_eq!(compute_bdp_window(500.0), 16);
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
        let black = vec![0u8; 16];
        convert_rgba_to_full_range_yuv420(&black, 2, 2, 8, true, &mut y, &mut u, &mut v).unwrap();
        assert_eq!(y, [0, 0, 0, 0]);
        assert_eq!(u, [128]);
        assert_eq!(v, [128]);

        let white = vec![255u8; 16];
        convert_rgba_to_full_range_yuv420(&white, 2, 2, 8, true, &mut y, &mut u, &mut v).unwrap();
        assert_eq!(y, [255, 255, 255, 255]);
        assert_eq!(u, [128]);
        assert_eq!(v, [128]);
    }

    #[test]
    fn encodes_bgra_frame_to_annex_b_h264() {
        let mut submitter = EgfxH264Submitter::new(SharedEgfxState::new(), 75);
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

        let encoded = submitter
            .encode_frame_h264(width, height, PixelFormat::BgrX32, &frame, stride, true)
            .expect("OpenH264 should encode 64x64 frame");
        assert!(
            encoded.starts_with(&[0, 0, 0, 1]) || encoded.starts_with(&[0, 0, 1]),
            "expected Annex-B H.264 NAL start code"
        );
    }
}
