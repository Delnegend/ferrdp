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

/// Event-driven wakeup signals sent from the EGFX DVC handler to the PipeWire capture loop.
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

type WakeCallback = Arc<dyn Fn(EgfxWakeEvent) + Send + Sync>;

/// Shared handle connecting `FerrdpGfxFactory` (per-connection EGFX DVC server)
/// with the PipeWire video capture loop so frames can be encoded to H.264 AVC420
/// and pushed proactively over `ServerEvent::Egfx`.
#[derive(Clone)]
pub struct SharedEgfxState {
    inner: Arc<Mutex<EgfxSlot>>,
    egfx_ready: Arc<AtomicBool>,
    acked_frames: Arc<AtomicU64>,
}

struct EgfxSlot {
    server: Option<GfxServerHandle>,
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    wake: Option<WakeCallback>,
    surface_id: Option<u16>,
    surface_size: (u16, u16),
}

impl SharedEgfxState {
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

    pub fn is_ready(&self) -> bool {
        self.egfx_ready.load(Ordering::Acquire)
    }

    /// Registers a wake callback invoked whenever EGFX becomes ready or receives a frame ACK.
    pub fn set_wake_callback(&self, wake: Option<WakeCallback>) {
        if let Ok(mut slot) = self.inner.lock() {
            slot.wake = wake;
        }
    }

    fn notify(&self, event: EgfxWakeEvent) {
        let cb = self.inner.lock().ok().and_then(|slot| slot.wake.clone());
        if let Some(wake) = cb {
            wake(event);
        }
    }

    fn reset_surface_state(&self) {
        self.acked_frames.store(0, Ordering::Release);
        if let Ok(mut slot) = self.inner.lock() {
            slot.surface_id = None;
            slot.surface_size = (0, 0);
        }
    }

    fn set_sender(&self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if let Ok(mut slot) = self.inner.lock() {
            slot.sender = Some(sender);
        }
    }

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
    shared: SharedEgfxState,
}

impl FerrdpGfxFactory {
    pub fn new(shared: SharedEgfxState) -> Self {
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

struct FerrdpGfxHandler {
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

/// Encodes raw BGRA/RGBA desktop frames to H.264 Annex-B bitstreams using OpenH264
/// and submits them over `ironrdp-egfx` (`AVC420`) when a client has negotiated EGFX.
pub struct EgfxH264Submitter {
    shared: SharedEgfxState,
    quality: u8,
    encoder: Option<Encoder>,
    encoded_size: (u16, u16),
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
}

impl EgfxH264Submitter {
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

    pub fn set_wake_callback(&self, wake: Option<WakeCallback>) {
        self.shared.set_wake_callback(wake);
    }

    /// Submits a desktop frame over EGFX H.264 AVC420.
    ///
    /// While EGFX is negotiating or backpressured, returns [`SubmitOutcome::Deferred`] so
    /// the caller never interleaves legacy FastPath bitmaps with EGFX startup.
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

        let (gfx_handle, sender, mut surface_id, prev_size) = {
            let Ok(slot) = self.shared.inner.lock() else {
                return SubmitOutcome::Deferred;
            };
            let (Some(srv), Some(tx)) = (slot.server.clone(), slot.sender.clone()) else {
                return SubmitOutcome::Deferred;
            };
            (srv, tx, slot.surface_id, slot.surface_size)
        };

        // Pre-flight check on EGFX readiness, AVC420 support, dynamic BDP window, and backpressure.
        let (channel_id, needs_keyframe, setup_dvc_messages) = {
            let Ok(mut gfx) = gfx_handle.lock() else {
                return SubmitOutcome::Deferred;
            };
            if !gfx.is_ready() {
                return SubmitOutcome::Deferred;
            }
            if !gfx.supports_avc420() {
                return SubmitOutcome::FallbackToBitmap;
            }
            let Some(cid) = gfx.channel_id() else {
                return SubmitOutcome::Deferred;
            };

            if let Some(qoe) = gfx.qoe_snapshot()
                && qoe.total_rtt_samples > 0
            {
                gfx.set_max_frames_in_flight(compute_bdp_window(qoe.avg_rtt_ms));
            }

            if gfx.should_backpressure() {
                return SubmitOutcome::Deferred;
            }

            let mut keyframe = false;
            let mut setup_msgs = Vec::new();
            if surface_id.is_none() || prev_size != (enc_w, enc_h) {
                let primary_monitor = Monitor {
                    left: 0,
                    top: 0,
                    right: i32::from(enc_w) - 1,
                    bottom: i32::from(enc_h) - 1,
                    flags: MonitorFlags::PRIMARY,
                };
                gfx.resize_with_monitors(enc_w, enc_h, vec![primary_monitor]);
                let Some(new_sid) = gfx.create_surface(enc_w, enc_h) else {
                    return SubmitOutcome::Deferred;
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
            return SubmitOutcome::Deferred;
        };

        let h264_bytes = match self.encode_frame_h264(
            enc_w,
            enc_h,
            pixel_format,
            frame_bytes,
            stride,
            needs_keyframe,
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
            let Ok(mut gfx) = gfx_handle.lock() else {
                return SubmitOutcome::Deferred;
            };
            if !gfx.is_ready() || !gfx.supports_avc420() {
                return SubmitOutcome::Deferred;
            }
            if gfx
                .send_avc420_frame(sid, &h264_bytes, &[region], timestamp_ms)
                .is_none()
            {
                return SubmitOutcome::Deferred;
            }
            gfx.drain_output()
        };

        if dvc_messages.is_empty() {
            return SubmitOutcome::Deferred;
        }

        match encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL) {
            Ok(messages) => {
                if needs_keyframe {
                    info!(
                        surface_id = sid,
                        width = enc_w,
                        height = enc_h,
                        bytes = h264_bytes.len(),
                        "Sent H.264 EGFX keyframe"
                    );
                }
                let _ = sender.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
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
            self.y_plane.resize(w * h, 0);
            self.u_plane.resize((w / 2) * (h / 2), 128);
            self.v_plane.resize((w / 2) * (h / 2), 128);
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
    let row_bytes = width * 4;
    if stride < row_bytes || src.len() < stride.saturating_mul(height) {
        anyhow::bail!("video frame shorter than expected stride * height");
    }

    let half_w = width / 2;
    let (r_off, g_off, b_off) = if is_bgra { (2, 1, 0) } else { (0, 1, 2) };

    for by in 0..(height / 2) {
        let y0 = by * 2;
        let y1 = y0 + 1;
        let src_row0 = &src[y0 * stride..y0 * stride + row_bytes];
        let src_row1 = &src[y1 * stride..y1 * stride + row_bytes];
        let (y_row0, y_row1) = y_plane[y0 * width..y0 * width + width * 2].split_at_mut(width);
        let u_row = &mut u_plane[by * half_w..by * half_w + half_w];
        let v_row = &mut v_plane[by * half_w..by * half_w + half_w];

        for bx in 0..half_w {
            let x0 = bx * 2;
            let p00 = x0 * 4;
            let p01 = (x0 + 1) * 4;

            let r00 = i32::from(src_row0[p00 + r_off]);
            let g00 = i32::from(src_row0[p00 + g_off]);
            let b00 = i32::from(src_row0[p00 + b_off]);

            let r01 = i32::from(src_row0[p01 + r_off]);
            let g01 = i32::from(src_row0[p01 + g_off]);
            let b01 = i32::from(src_row0[p01 + b_off]);

            let r10 = i32::from(src_row1[p00 + r_off]);
            let g10 = i32::from(src_row1[p00 + g_off]);
            let b10 = i32::from(src_row1[p00 + b_off]);

            let r11 = i32::from(src_row1[p01 + r_off]);
            let g11 = i32::from(src_row1[p01 + g_off]);
            let b11 = i32::from(src_row1[p01 + b_off]);

            y_row0[x0] = rgb_to_y_full_bt709(r00, g00, b00);
            y_row0[x0 + 1] = rgb_to_y_full_bt709(r01, g01, b01);
            y_row1[x0] = rgb_to_y_full_bt709(r10, g10, b10);
            y_row1[x0 + 1] = rgb_to_y_full_bt709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            u_row[bx] = ((-29 * r_avg - 99 * g_avg + 128 * b_avg + 128) >> 8)
                .saturating_add(128)
                .clamp(0, 255) as u8;
            v_row[bx] = ((128 * r_avg - 116 * g_avg - 12 * b_avg + 128) >> 8)
                .saturating_add(128)
                .clamp(0, 255) as u8;
        }
    }

    Ok(())
}

#[inline]
fn rgb_to_y_full_bt709(r: i32, g: i32, b: i32) -> u8 {
    ((54 * r + 183 * g + 19 * b + 128) >> 8).clamp(0, 255) as u8
}

/// Sizes the in-flight frame window from measured RTT (Bandwidth-Delay Product at 60 fps),
/// floored at 2 frames to avoid stop-and-wait stalls and capped at 16 frames.
pub fn compute_bdp_window(avg_rtt_ms: f32) -> u32 {
    if !avg_rtt_ms.is_finite() || avg_rtt_ms <= 0.0 {
        return 2;
    }
    ((avg_rtt_ms * 0.06).ceil() as u32).clamp(2, 16)
}

/// Maps quality (0..=100) to an OpenH264 target bitrate (1 Mbps .. 20 Mbps).
pub fn quality_to_bitrate_bps(quality: u8) -> u32 {
    let q = u32::from(quality.min(100));
    1_000_000 + (q * 190_000)
}

/// Maps quality (0..=100) to an H.264 quantization parameter (18 .. 40, lower = sharper).
pub fn quality_to_qp(quality: u8) -> u8 {
    let q = quality.min(100);
    40 - ((u16::from(q) * 22) / 100) as u8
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
            px[0] = (idx % 255) as u8;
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
