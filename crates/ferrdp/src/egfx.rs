// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::pdu::{
    Avc420Region, CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitiesV10Flags,
    CapabilitiesV11Flags, CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags,
    CapabilitiesV107Flags, CapabilitySet,
};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer, QoeMetrics};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::{
    EgfxServerMessage, GfxContext, GfxDvcBridge, GfxServerFactory, GfxServerHandle, PixelFormat,
    ServerEvent, ServerEventSender,
};
use ironrdp_svc::ChannelFlags;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile,
    RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use pixel_simd::{
    Avc444Nv12Mut, ContentRect, ScaleMap, convert_scaled_rgba_to_avc444_nv12,
    convert_scaled_rgba_to_full_range_i420, convert_scaled_rgba_to_full_range_nv12,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use vaapi_h264::{VaapiEncoderConfig, VaapiH264Encoder, VaapiHevcEncoder, VaapiRateControl};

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

/// Tracked EGFX surface mapped to one monitor output slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SurfaceEntry {
    /// Server-assigned EGFX surface ID.
    surface_id: u16,
    /// Encoded dimensions `(width, height)` of the surface.
    size: (u16, u16),
    /// Output mapping origin `(x, y)` inside the virtual desktop.
    origin: (u32, u32),
}

/// Mutable state synchronized inside [`SharedEgfxState`].
struct EgfxSlot {
    /// Shared `ironrdp-egfx` server handle attached to the active DVC channel.
    server: Option<GfxServerHandle>,
    /// Server event channel used to push encoded DVC PDUs into `ironrdp-server`.
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Lock-free wakeup callbacks registered per monitor capture slot.
    wake_callbacks: BTreeMap<usize, WakeCallback>,
    /// Active EGFX surfaces keyed by monitor slot index (`0` for primary).
    surfaces: BTreeMap<usize, SurfaceEntry>,
    /// Whether `ResetGraphics` has been sent for the current channel/layout.
    graphics_initialized: bool,
    /// Explicit multi-monitor virtual desktop bounding box, if active.
    virtual_desktop_size: Option<(u16, u16)>,
    /// Virtual desktop dimensions last advertised via `ResetGraphics`.
    active_desktop_size: (u16, u16),
    /// Normalized monitor layout reported by the client or multi-monitor portal.
    monitors: Vec<Monitor>,
    /// Set when `monitors` changed so the next submission re-emits `ResetGraphics`.
    monitors_dirty: bool,
}

impl SharedEgfxState {
    /// Creates an unattached [`SharedEgfxState`] for a new connection.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(EgfxSlot {
                server: None,
                sender: None,
                wake_callbacks: BTreeMap::new(),
                surfaces: BTreeMap::new(),
                graphics_initialized: false,
                virtual_desktop_size: None,
                active_desktop_size: (0, 0),
                monitors: Vec::new(),
                monitors_dirty: false,
            })),
            egfx_ready: Arc::new(AtomicBool::new(false)),
            acked_frames: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Updates the client-negotiated monitor rectangles advertised in `ResetGraphics`.
    pub fn set_monitors(&self, monitors: Vec<Monitor>) {
        if let Ok(mut slot) = self.inner.lock()
            && slot.monitors != monitors
        {
            slot.monitors = monitors;
            slot.monitors_dirty = true;
        }
    }

    /// Configures a multi-monitor virtual desktop bounding box and monitor layout for `ResetGraphics`.
    pub fn set_virtual_desktop(&self, width: u16, height: u16, monitors: Vec<Monitor>) {
        if let Ok(mut slot) = self.inner.lock() {
            let new_size = Some((width & !1, height & !1));
            if slot.virtual_desktop_size != new_size || slot.monitors != monitors {
                slot.virtual_desktop_size = new_size;
                slot.monitors = monitors;
                slot.monitors_dirty = true;
            }
        }
    }

    /// Returns `true` after the client and server have negotiated EGFX capabilities.
    pub fn is_ready(&self) -> bool {
        self.egfx_ready.load(Ordering::Acquire)
    }

    /// Registers or clears a wake callback for `monitor_slot` invoked on ready / frame ACK.
    pub fn set_wake_callback(&self, monitor_slot: usize, wake: Option<WakeCallback>) {
        if let Ok(mut slot) = self.inner.lock() {
            if let Some(cb) = wake {
                slot.wake_callbacks.insert(monitor_slot, cb);
            } else {
                slot.wake_callbacks.remove(&monitor_slot);
            }
        }
    }

    /// Invokes all registered wake callbacks after releasing the internal slot lock.
    fn notify(&self, event: EgfxWakeEvent) {
        let callbacks: Vec<WakeCallback> = self.inner.lock().map_or_else(
            |_| Vec::new(),
            |slot| slot.wake_callbacks.values().cloned().collect(),
        );
        for wake in callbacks {
            wake(event);
        }
    }

    /// Clears tracked surface state so the next frame sends `ResetGraphics` + `CreateSurface`.
    fn reset_surface_state(&self) {
        self.acked_frames.store(0, Ordering::Release);
        if let Ok(mut slot) = self.inner.lock() {
            slot.surfaces.clear();
            slot.graphics_initialized = false;
            slot.active_desktop_size = (0, 0);
        }
    }

    /// Returns `true` when `ResetGraphics` must be emitted before the next frame.
    fn needs_graphics_reset(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|slot| !slot.graphics_initialized)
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
            slot.surfaces.clear();
            slot.graphics_initialized = false;
            slot.active_desktop_size = (0, 0);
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
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(FerrdpGfxHandler {
            shared: self.shared.clone(),
        })
    }

    fn build_server_with_handle(&self, ctx: GfxContext) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let handler = self.build_gfx_handler(ctx);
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

/// User video codec preference resolved from `FERRDP_VIDEO_CODEC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoCodecPreference {
    /// Automatically prefer HEVC (when negotiated and supported by VA-API), else AVC444, else AVC420.
    Auto,
    /// Prefer HEVC 4:2:0 (falling back to AVC444/AVC420 if unavailable).
    Hevc,
    /// Skip HEVC and prefer H.264 AVC444 (falling back to AVC420 if unavailable).
    Avc444,
    /// Force H.264 AVC420 only.
    Avc420,
}

impl VideoCodecPreference {
    /// Parses `FERRDP_VIDEO_CODEC` (`auto`, `hevc`/`h265`, `avc444`, `avc420`/`h264`).
    fn from_env() -> Self {
        let Ok(raw) = std::env::var("FERRDP_VIDEO_CODEC") else {
            return Self::Auto;
        };
        Self::parse(&raw)
    }

    /// Parses a codec preference string case-insensitively, defaulting to [`Self::Auto`].
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "hevc420" => Self::Hevc,
            "avc444" | "h264-444" => Self::Avc444,
            "avc420" | "avc" | "h264" => Self::Avc420,
            _ => Self::Auto,
        }
    }

    /// Returns `true` when HEVC 4:2:0 is permitted by this preference.
    const fn allows_hevc(self) -> bool {
        matches!(self, Self::Auto | Self::Hevc)
    }

    /// Returns `true` when H.264 AVC444 is permitted by this preference.
    const fn allows_avc444(self) -> bool {
        matches!(self, Self::Auto | Self::Hevc | Self::Avc444)
    }
}

/// Active EGFX video codec mode selected for a connection/encoder instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveCodecMode {
    /// Single-stream H.265/HEVC Main Profile 4:2:0 (`RDPGFX_CODECID_HEVC420`).
    Hevc420,
    /// Single-stream interleaved H.264 4:4:4 (`RDPGFX_CODECID_AVC444`).
    Avc444,
    /// Single-stream H.264 4:2:0 (`RDPGFX_CODECID_AVC420`).
    Avc420,
}

impl GraphicsPipelineHandler for FerrdpGfxHandler {
    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        let offer_hevc = !env_flag_enabled("FERRDP_DISABLE_VAAPI")
            && VideoCodecPreference::from_env().allows_hevc();
        let v11_hevc_flags = if offer_hevc {
            CapabilitiesV11Flags::SMALL_CACHE | CapabilitiesV11Flags::HEVC_ENABLE
        } else {
            CapabilitiesV11Flags::SMALL_CACHE
        };
        vec![
            CapabilitySet::V11_5 {
                flags: v11_hevc_flags,
            },
            CapabilitySet::V11_3 {
                flags: v11_hevc_flags,
            },
            CapabilitySet::V11_2 {
                flags: v11_hevc_flags,
            },
            CapabilitySet::V11_1 {
                flags: CapabilitiesV11Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_5 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_3 {
                flags: CapabilitiesV103Flags::empty(),
            },
            CapabilitySet::V10_2 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    }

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
        info!(?negotiated, "EGFX Graphics Pipeline ready");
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

/// Active video encoder implementation (hardware VA-API HEVC/H.264 preferred, `OpenH264` fallback).
enum H264EncoderBackend {
    /// Hardware-accelerated VA-API HEVC Main Profile encoder (NV12 input).
    VaapiHevc(Box<VaapiHevcEncoder>),
    /// Hardware-accelerated VA-API Constrained Baseline H.264 encoder (NV12 input).
    Vaapi(Box<VaapiH264Encoder>),
    /// Software `OpenH264` Baseline encoder (planar I420 input).
    OpenH264(Box<Encoder>),
}

/// Encoded video frame payload emitted by [`EgfxH264Submitter`].
enum EncodedEgfxPayload {
    /// Single-stream H.265/HEVC 4:2:0 (`HEVC420`) Annex-B bitstream.
    Hevc420 {
        /// Raw Annex-B HEVC NAL units (`VPS/SPS/PPS/IDR` on keyframes, `TRAIL_R` on P-frames).
        bitstream: Vec<u8>,
        /// Whether this frame is an IDR keyframe (`frameAttributes` bit 0 for V11.3/V11.5).
        is_keyframe: bool,
    },
    /// Single-stream H.264 4:2:0 (`AVC420`) Annex-B bitstream.
    Avc420(Vec<u8>),
    /// Dual-stream H.264 4:4:4 (`AVC444`) Annex-B bitstreams `(luma, chroma)`.
    Avc444 {
        /// Primary 4:2:0 luma + averaged chroma stream.
        luma: Vec<u8>,
        /// Auxiliary 4:2:0 high-frequency chroma refinement stream.
        chroma: Vec<u8>,
    },
}

/// Adaptive quantization controller adjusting QP dynamically from EGFX RTT and backpressure.
struct AdaptiveQpController {
    /// Baseline QP derived from the user's configured `quality` (`18..=40`).
    base_qp: u8,
    /// Active quantization parameter (`base_qp..=min(base_qp + 10, 38)`).
    current_qp: u8,
    /// Whether runtime adaptive quality adjustment is enabled (`!static_quality`).
    enabled: bool,
    /// Previous `QoeSnapshot::backpressure_count` used to detect newly dropped/delayed frames.
    last_backpressure_count: u64,
    /// Consecutive smooth frames observed before stepping QP back down toward `base_qp`.
    smooth_streak: u32,
}

impl AdaptiveQpController {
    /// Creates an adaptive QP controller initialized at `base_qp`.
    const fn new(base_qp: u8, enabled: bool) -> Self {
        Self {
            base_qp,
            current_qp: base_qp,
            enabled,
            last_backpressure_count: 0,
            smooth_streak: 0,
        }
    }

    /// Returns the currently active quantization parameter.
    const fn current_qp(&self) -> u8 {
        self.current_qp
    }

    /// Updates `current_qp` from measured `avg_rtt_ms` and cumulative `backpressure_count`.
    fn observe(&mut self, avg_rtt_ms: f32, backpressure_count: u64) -> u8 {
        if !self.enabled {
            return self.base_qp;
        }
        let max_qp = self.base_qp.saturating_add(10).min(38);
        let had_backpressure = backpressure_count > self.last_backpressure_count;
        self.last_backpressure_count = backpressure_count;

        if had_backpressure || (avg_rtt_ms.is_finite() && avg_rtt_ms > 80.0) {
            self.smooth_streak = 0;
            self.current_qp = self.current_qp.saturating_add(2).min(max_qp);
        } else if avg_rtt_ms.is_finite() && avg_rtt_ms < 35.0 && self.current_qp > self.base_qp {
            self.smooth_streak = self.smooth_streak.saturating_add(1);
            if self.smooth_streak >= 15 {
                self.smooth_streak = 0;
                self.current_qp = self.current_qp.saturating_sub(1).max(self.base_qp);
            }
        } else {
            self.smooth_streak = 0;
        }
        self.current_qp
    }
}

/// Active-stream interval between periodic IDR keyframes so a client decoder that loses
/// reference state (for example after a DXVA/GPU reset) recovers automatically without
/// disconnecting, while idle desktops emit zero extra frames.
const PERIODIC_KEYFRAME_INTERVAL: Duration = Duration::from_secs(15);

/// Controls whether the next encoded frame emits an IDR keyframe and whether it bypasses
/// duplicate-frame skipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyframeTrigger {
    /// Normal inter-predicted P-frame; skipped when pixels are unchanged.
    None,
    /// Routine periodic IDR refresh; skipped while the desktop is idle, emitted on the next change.
    Periodic,
    /// Immediate recovery/setup IDR; bypasses duplicate-frame skipping.
    Explicit,
}

impl KeyframeTrigger {
    /// Returns `true` when the encoder must emit an IDR keyframe (SPS/PPS + I-slice).
    const fn encode_idr(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` when the frame must be sent even if its pixels match `last_frame_hash`.
    const fn bypass_dedup(self) -> bool {
        matches!(self, Self::Explicit)
    }
}

/// Encodes raw BGRA/RGBA desktop frames to H.264 Annex-B bitstreams (preferring VA-API
/// hardware encoding with automatic `OpenH264` fallback) and submits them over
/// `ironrdp-egfx` (`AVC444` when negotiated, otherwise `AVC420`).
#[allow(clippy::struct_excessive_bools)]
pub struct EgfxH264Submitter {
    /// Shared EGFX state linking this submitter to the active DVC server.
    shared: SharedEgfxState,
    /// Monitor slot index owned by this submitter (`0` for primary).
    monitor_slot: usize,
    /// Output mapping origin `(x, y)` inside the virtual desktop.
    output_origin: (u32, u32),
    /// Clamped video quality (`0..=100`) mapped to bitrate and quantization parameter.
    quality: u8,
    /// Dynamic quantization parameter controller driven by EGFX RTT and backpressure.
    adaptive_qp: AdaptiveQpController,
    /// Disables VA-API probing (from `FERRDP_DISABLE_VAAPI` or after a runtime VA-API H.264 error).
    vaapi_disabled: bool,
    /// Disables VA-API HEVC probing (after HEVC init/encode error or `FERRDP_VIDEO_CODEC`).
    hevc_disabled: bool,
    /// Disables `AVC444` chroma refinement (from `FERRDP_DISABLE_AVC444`).
    avc444_disabled: bool,
    /// User codec preference resolved from `FERRDP_VIDEO_CODEC`.
    codec_pref: VideoCodecPreference,
    /// Lazily initialized video encoder backend recreated on resolution or codec mode changes.
    encoder: Option<H264EncoderBackend>,
    /// Dimensions `(width, height)` currently configured on `encoder`.
    encoded_size: (u16, u16),
    /// Codec mode currently configured on `encoder`.
    encoded_mode: ActiveCodecMode,
    /// Cached scaling and letterboxing coordinate lookup tables.
    scale_map: ScaleMap,
    /// 128-bit fingerprint of the last encoded YUV frame for duplicate-frame skipping.
    last_frame_hash: Option<(u64, u64)>,
    /// Set when an encoded H.264 frame could not be transmitted so the next frame forces an IDR.
    force_next_keyframe: bool,
    /// Timestamp of the last transmitted IDR keyframe for active-stream periodic refresh.
    last_keyframe_at: Option<Instant>,
    /// Reusable full-range Y plane buffer shared by both VA-API (NV12) and `OpenH264` (I420).
    y_plane: Vec<u8>,
    /// Reusable interleaved UV plane buffer used by the VA-API NV12 backend.
    uv_plane: Vec<u8>,
    /// Reusable subsampled U plane buffer used by the `OpenH264` I420 backend.
    u_plane: Vec<u8>,
    /// Reusable subsampled V plane buffer used by the `OpenH264` I420 backend.
    v_plane: Vec<u8>,
    /// Auxiliary `AVC444` Y plane buffer (`enc_w * aux_h`).
    aux_y_plane: Vec<u8>,
    /// Auxiliary `AVC444` NV12 UV plane buffer (`enc_w * (aux_h / 2)`).
    aux_uv_plane: Vec<u8>,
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
    /// Selected video codec mode (`Hevc420`, `Avc444`, or `Avc420`) for this frame.
    codec_mode: ActiveCodecMode,
    /// Target quantization parameter for this frame.
    target_qp: u8,
    /// Any `ResetGraphics` + `CreateSurface` + `MapSurfaceToOutput` PDUs to send atomically
    /// ahead of the upcoming IDR keyframe.
    setup_dvc_messages: Vec<ironrdp_dvc::DvcMessage>,
}

/// Checks whether a boolean environment variable override is explicitly enabled.
fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|val| {
        let trimmed = val.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

impl EgfxH264Submitter {
    /// Creates a new H.264 submitter bound to `shared` for monitor slot `0` at `(0, 0)`.
    ///
    /// Probes VA-API hardware encoding automatically unless `FERRDP_DISABLE_VAAPI` is set,
    /// and enables `AVC444` when negotiated unless `FERRDP_DISABLE_AVC444` is set.
    pub fn new(shared: SharedEgfxState, quality: u8, adaptive_quality: bool) -> Self {
        Self::new_for_monitor(shared, 0, (0, 0), quality, adaptive_quality)
    }

    /// Creates a new H.264 submitter for a specific `monitor_slot` mapped to `output_origin`.
    pub fn new_for_monitor(
        shared: SharedEgfxState,
        monitor_slot: usize,
        output_origin: (u32, u32),
        quality: u8,
        adaptive_quality: bool,
    ) -> Self {
        let mut submitter = Self::new_with_options(
            shared,
            quality,
            adaptive_quality,
            !env_flag_enabled("FERRDP_DISABLE_VAAPI"),
            !env_flag_enabled("FERRDP_DISABLE_AVC444"),
            VideoCodecPreference::from_env(),
        );
        submitter.monitor_slot = monitor_slot;
        submitter.output_origin = output_origin;
        submitter
    }

    /// Creates a new video submitter with explicit VA-API, `AVC444`, and codec preference toggles.
    fn new_with_options(
        shared: SharedEgfxState,
        quality: u8,
        adaptive_quality: bool,
        enable_vaapi: bool,
        enable_avc444: bool,
        codec_pref: VideoCodecPreference,
    ) -> Self {
        let clamped_q = quality.min(100);
        Self {
            shared,
            monitor_slot: 0,
            output_origin: (0, 0),
            quality: clamped_q,
            adaptive_qp: AdaptiveQpController::new(quality_to_qp(clamped_q), adaptive_quality),
            vaapi_disabled: !enable_vaapi,
            hevc_disabled: !enable_vaapi || !codec_pref.allows_hevc(),
            avc444_disabled: !enable_avc444 || !codec_pref.allows_avc444(),
            codec_pref,
            encoder: None,
            encoded_size: (0, 0),
            encoded_mode: ActiveCodecMode::Avc420,
            scale_map: ScaleMap::default(),
            last_frame_hash: None,
            force_next_keyframe: false,
            last_keyframe_at: None,
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
            u_plane: Vec::new(),
            v_plane: Vec::new(),
            aux_y_plane: Vec::new(),
            aux_uv_plane: Vec::new(),
        }
    }

    /// Returns a short identifier for the currently active video encoder backend.
    const fn backend_name(&self) -> &'static str {
        match self.encoder {
            Some(H264EncoderBackend::VaapiHevc(_) | H264EncoderBackend::Vaapi(_)) => "vaapi",
            Some(H264EncoderBackend::OpenH264(_)) => "openh264",
            None => "uninitialized",
        }
    }

    /// Registers or clears the lock-free wake callback for this submitter's monitor slot.
    pub fn set_wake_callback(&self, wake: Option<WakeCallback>) {
        self.shared.set_wake_callback(self.monitor_slot, wake);
    }

    /// Forces the next submitted frame to emit a full IDR keyframe, bypassing duplicate-frame
    /// skipping.
    pub const fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
        self.last_frame_hash = None;
    }

    /// Resets EGFX surface state and forces a fresh IDR keyframe so the next frame sends
    /// `DeleteSurface` + `ResetGraphics` + `CreateSurface` + `MapSurfaceToOutput` + IDR.
    ///
    /// Recreating the surface tears down and re-initializes the client's H.264/AVC444
    /// decoder context (recovering a stuck client decoder on window minimize/restore
    /// without disconnecting).
    pub fn reset_surface(&mut self) {
        self.shared.reset_surface_state();
        self.request_keyframe();
    }

    /// Returns whether an explicit keyframe has been requested for the next frame.
    #[cfg(test)]
    pub const fn has_pending_keyframe(&self) -> bool {
        self.force_next_keyframe
    }

    /// Returns whether the next submitted frame will re-emit `ResetGraphics` and a fresh surface.
    #[cfg(test)]
    pub fn has_pending_surface_reset(&self) -> bool {
        self.shared.needs_graphics_reset()
    }

    /// Determines whether the upcoming frame should emit an explicit, periodic, or no IDR keyframe.
    fn keyframe_trigger(&self, needs_keyframe: bool) -> KeyframeTrigger {
        if needs_keyframe || self.force_next_keyframe {
            KeyframeTrigger::Explicit
        } else if self
            .last_keyframe_at
            .is_some_and(|at| at.elapsed() >= PERIODIC_KEYFRAME_INTERVAL)
        {
            KeyframeTrigger::Periodic
        } else {
            KeyframeTrigger::None
        }
    }

    /// Ensures `ResetGraphics` and this monitor slot's mapped surface are initialized on `gfx`.
    fn ensure_surface_mapped(
        &self,
        gfx: &mut GraphicsPipelineServer,
        enc_w: u16,
        enc_h: u16,
    ) -> std::result::Result<(u16, bool, Vec<ironrdp_dvc::DvcMessage>), SubmitOutcome> {
        let Ok(mut slot) = self.shared.inner.lock() else {
            return Err(SubmitOutcome::Deferred);
        };
        let desired_desktop = slot.virtual_desktop_size.unwrap_or((enc_w, enc_h));
        if !slot.graphics_initialized
            || slot.active_desktop_size != desired_desktop
            || slot.monitors_dirty
        {
            let monitors = if slot.monitors.is_empty() {
                vec![Monitor {
                    left: 0,
                    top: 0,
                    right: i32::from(desired_desktop.0).saturating_sub(1),
                    bottom: i32::from(desired_desktop.1).saturating_sub(1),
                    flags: MonitorFlags::PRIMARY,
                }]
            } else {
                slot.monitors.clone()
            };
            gfx.resize_with_monitors(desired_desktop.0, desired_desktop.1, monitors);
            slot.surfaces.clear();
            slot.graphics_initialized = true;
            slot.active_desktop_size = desired_desktop;
            slot.monitors_dirty = false;
        }

        if let Some(entry) = slot.surfaces.get(&self.monitor_slot).copied()
            && entry.size == (enc_w, enc_h)
            && entry.origin == self.output_origin
        {
            return Ok((entry.surface_id, false, Vec::new()));
        }

        let Some(new_sid) = gfx.create_surface(enc_w, enc_h) else {
            return Err(SubmitOutcome::Deferred);
        };
        gfx.map_surface_to_output(new_sid, self.output_origin.0, self.output_origin.1);
        let setup_msgs = gfx.drain_output();
        slot.surfaces.insert(
            self.monitor_slot,
            SurfaceEntry {
                surface_id: new_sid,
                size: (enc_w, enc_h),
                origin: self.output_origin,
            },
        );
        Ok((new_sid, true, setup_msgs))
    }

    /// Checks EGFX readiness, updates BDP pacing and adaptive QP, ensures the mapped surface
    /// matches `(enc_w, enc_h)` at `self.output_origin`, and flushes surface-creation PDUs.
    fn prepare_submission(
        &mut self,
        enc_w: u16,
        enc_h: u16,
    ) -> std::result::Result<PreparedSubmission, SubmitOutcome> {
        let (gfx_handle, sender) = {
            let Ok(slot) = self.shared.inner.lock() else {
                return Err(SubmitOutcome::Deferred);
            };
            let (Some(srv), Some(tx)) = (slot.server.clone(), slot.sender.clone()) else {
                return Err(SubmitOutcome::Deferred);
            };
            (srv, tx)
        };

        let (channel_id, surface_id, needs_keyframe, codec_mode, target_qp, setup_dvc_messages) = {
            let Ok(mut gfx) = gfx_handle.lock() else {
                return Err(SubmitOutcome::Deferred);
            };
            if !gfx.is_ready() {
                return Err(SubmitOutcome::Deferred);
            }
            if !gfx.supports_hevc420() && !gfx.supports_avc420() {
                return Err(SubmitOutcome::FallbackToBitmap);
            }
            let Some(cid) = gfx.channel_id() else {
                return Err(SubmitOutcome::Deferred);
            };

            let mut target_qp = self.adaptive_qp.current_qp();
            // Skip the very first sample because frame 0 includes client decoder cold-start latency.
            if let Some(qoe) = gfx.qoe_snapshot()
                && qoe.total_rtt_samples >= 2
            {
                gfx.set_max_frames_in_flight(compute_bdp_window(qoe.avg_rtt_ms));
                if qoe.total_rtt_samples >= 4 {
                    target_qp = self
                        .adaptive_qp
                        .observe(qoe.avg_rtt_ms, qoe.backpressure_count);
                }
            }

            if !self.shared.needs_graphics_reset() && gfx.should_backpressure() {
                return Err(SubmitOutcome::Deferred);
            }

            let codec_mode = if !self.hevc_disabled
                && !self.vaapi_disabled
                && self.codec_pref.allows_hevc()
                && gfx.supports_hevc420()
                && enc_w >= 64
                && enc_h >= 64
            {
                ActiveCodecMode::Hevc420
            } else if !gfx.supports_avc420() {
                return Err(SubmitOutcome::FallbackToBitmap);
            } else if !self.avc444_disabled
                && self.codec_pref.allows_avc444()
                && gfx.supports_avc444()
            {
                ActiveCodecMode::Avc444
            } else {
                ActiveCodecMode::Avc420
            };
            let (sid, keyframe, setup_msgs) = self.ensure_surface_mapped(&mut gfx, enc_w, enc_h)?;
            (cid, sid, keyframe, codec_mode, target_qp, setup_msgs)
        };

        Ok(PreparedSubmission {
            gfx_handle,
            sender,
            channel_id,
            surface_id,
            needs_keyframe,
            codec_mode,
            target_qp,
            setup_dvc_messages,
        })
    }

    /// Rolls back keyframe, hash, and unsent surface-setup state when a frame cannot be queued.
    fn abort_unsubmitted_frame(&mut self, has_setup: bool) {
        self.force_next_keyframe = true;
        self.last_frame_hash = None;
        if has_setup {
            self.shared.reset_surface_state();
        }
    }

    /// Queues an encoded video payload onto `gfx_handle` and drains the resulting EGFX PDUs.
    fn queue_encoded_frame(
        gfx_handle: &GfxServerHandle,
        surface_id: u16,
        payload: &EncodedEgfxPayload,
        region: Avc420Region,
        timestamp_ms: u32,
    ) -> Option<Vec<ironrdp_dvc::DvcMessage>> {
        let mut gfx = gfx_handle.lock().ok()?;
        if !gfx.is_ready() {
            return None;
        }
        let queued = match payload {
            EncodedEgfxPayload::Hevc420 {
                bitstream,
                is_keyframe,
            } => {
                gfx.send_hevc420_frame(surface_id, bitstream, &[region], *is_keyframe, timestamp_ms)
            }
            EncodedEgfxPayload::Avc420(bytes) => {
                gfx.send_avc420_frame(surface_id, bytes, &[region], timestamp_ms)
            }
            EncodedEgfxPayload::Avc444 { luma, chroma } => gfx.send_avc444_frame(
                surface_id,
                luma,
                std::slice::from_ref(&region),
                Some(chroma),
                Some(std::slice::from_ref(&region)),
                timestamp_ms,
            ),
        };
        queued?;
        let msgs = gfx.drain_output();
        drop(gfx);
        (!msgs.is_empty()).then_some(msgs)
    }

    /// Submits a raw desktop frame over EGFX (`HEVC420`, `AVC444`, or `AVC420`),
    /// fusing scaling, letterboxing, and BGRA-to-YUV conversion directly into the encoder planes.
    ///
    /// While EGFX is negotiating or backpressured, returns [`SubmitOutcome::Deferred`] so
    /// the caller never interleaves legacy `FastPath` bitmaps with EGFX startup.
    pub fn submit_frame(&mut self, frame: &RawVideoFrame<'_>, timestamp_ms: u32) -> SubmitOutcome {
        if !self.shared.is_ready() {
            return SubmitOutcome::Deferred;
        }

        // Video 4:2:0 requires even dimensions >= 2x2.
        let enc_w = frame.dst_width & !1;
        let enc_h = frame.dst_height & !1;
        if enc_w < 2 || enc_h < 2 {
            return SubmitOutcome::FallbackToBitmap;
        }

        let mut prep = match self.prepare_submission(enc_w, enc_h) {
            Ok(prep) => prep,
            Err(outcome) => return outcome,
        };

        let has_setup = !prep.setup_dvc_messages.is_empty();
        let keyframe = self.keyframe_trigger(prep.needs_keyframe);
        let payload = match self.encode_frame_video(
            frame,
            enc_w,
            enc_h,
            keyframe,
            prep.codec_mode,
            prep.target_qp,
        ) {
            Ok(Some(payload)) => payload,
            Ok(None) => {
                if has_setup {
                    self.shared.reset_surface_state();
                }
                return SubmitOutcome::Sent;
            }
            Err(err) => {
                if has_setup {
                    self.shared.reset_surface_state();
                }
                warn!(error = %err, "EGFX video frame encoding failed; falling back to bitmap");
                return SubmitOutcome::FallbackToBitmap;
            }
        };

        let region = Avc420Region::full_frame(enc_w, enc_h, prep.target_qp);
        let (codec_label, payload_bytes) = match &payload {
            EncodedEgfxPayload::Hevc420 { bitstream, .. } => ("hevc420", bitstream.len()),
            EncodedEgfxPayload::Avc420(bytes) => ("avc420", bytes.len()),
            EncodedEgfxPayload::Avc444 { luma, chroma } => {
                ("avc444", luma.len().saturating_add(chroma.len()))
            }
        };
        let Some(dvc_messages) = Self::queue_encoded_frame(
            &prep.gfx_handle,
            prep.surface_id,
            &payload,
            region,
            timestamp_ms,
        ) else {
            self.abort_unsubmitted_frame(has_setup);
            return SubmitOutcome::Deferred;
        };

        let mut all_dvc_messages = std::mem::take(&mut prep.setup_dvc_messages);
        all_dvc_messages.extend(dvc_messages);

        match encode_dvc_messages(
            prep.channel_id,
            all_dvc_messages,
            ChannelFlags::SHOW_PROTOCOL,
        ) {
            Ok(messages) => {
                self.record_transmitted_frame(
                    keyframe,
                    &prep,
                    codec_label,
                    (enc_w, enc_h),
                    payload_bytes,
                );
                let _ = prep
                    .sender
                    .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                        messages,
                    }));
                SubmitOutcome::Sent
            }
            Err(err) => {
                self.abort_unsubmitted_frame(has_setup);
                warn!(error = %err, "Failed encoding EGFX DVC messages");
                SubmitOutcome::FallbackToBitmap
            }
        }
    }

    /// Updates keyframe tracking state and logs explicit or periodic IDR transmissions.
    fn record_transmitted_frame(
        &mut self,
        keyframe: KeyframeTrigger,
        prep: &PreparedSubmission,
        codec_label: &str,
        size: (u16, u16),
        payload_bytes: usize,
    ) {
        self.force_next_keyframe = false;
        if keyframe.encode_idr() || self.last_keyframe_at.is_none() {
            self.last_keyframe_at = Some(Instant::now());
        }
        match keyframe {
            KeyframeTrigger::Explicit => {
                info!(
                    backend = self.backend_name(),
                    codec = codec_label,
                    surface_id = prep.surface_id,
                    width = size.0,
                    height = size.1,
                    qp = prep.target_qp,
                    bytes = payload_bytes,
                    "Sent EGFX video keyframe"
                );
            }
            KeyframeTrigger::Periodic => {
                debug!(
                    backend = self.backend_name(),
                    codec = codec_label,
                    surface_id = prep.surface_id,
                    width = size.0,
                    height = size.1,
                    qp = prep.target_qp,
                    bytes = payload_bytes,
                    "Sent periodic EGFX video keyframe"
                );
            }
            KeyframeTrigger::None => {}
        }
    }

    /// Ensures the active video encoder (VA-API HEVC, VA-API H.264, or `OpenH264` fallback)
    /// and reusable YUV plane buffers match `(enc_w, enc_h)` and `requested_mode`.
    #[allow(clippy::too_many_lines)]
    fn ensure_encoder(
        &mut self,
        enc_w: u16,
        enc_h: u16,
        requested_mode: ActiveCodecMode,
    ) -> Result<()> {
        let want_vaapi = !self.vaapi_disabled && enc_w >= 16 && enc_h >= 16;
        let want_hevc = requested_mode == ActiveCodecMode::Hevc420
            && want_vaapi
            && !self.hevc_disabled
            && enc_w >= 64
            && enc_h >= 64;
        let effective_mode = if want_hevc {
            ActiveCodecMode::Hevc420
        } else if want_vaapi
            && (requested_mode == ActiveCodecMode::Avc444
                || (requested_mode == ActiveCodecMode::Hevc420
                    && !self.avc444_disabled
                    && self.codec_pref.allows_avc444()))
        {
            ActiveCodecMode::Avc444
        } else {
            ActiveCodecMode::Avc420
        };

        if self.encoder.is_some()
            && self.encoded_size == (enc_w, enc_h)
            && self.encoded_mode == effective_mode
        {
            return Ok(());
        }

        let w = usize::from(enc_w);
        let h = usize::from(enc_h);
        let aux_h = enc_h.div_ceil(16).saturating_mul(16);
        let aux_h_usize = usize::from(aux_h);

        if want_hevc {
            let qp = quality_to_qp(self.quality);
            let vaapi_cfg = VaapiEncoderConfig {
                width: enc_w,
                height: enc_h,
                fps: 60,
                qp,
                bitrate_bps: quality_to_bitrate_bps(self.quality),
                rate_control: VaapiRateControl::Cqp,
            };
            match VaapiHevcEncoder::new(vaapi_cfg) {
                Ok(hevc_enc) => {
                    let info = hevc_enc.info().clone();
                    info!(
                        device = %info.device_path,
                        vendor = %info.vendor,
                        width = enc_w,
                        height = enc_h,
                        qp,
                        "Initialized VA-API hardware HEVC encoder"
                    );
                    self.encoder = Some(H264EncoderBackend::VaapiHevc(Box::new(hevc_enc)));
                    self.encoded_size = (enc_w, enc_h);
                    self.encoded_mode = ActiveCodecMode::Hevc420;
                    self.last_frame_hash = None;
                    self.last_keyframe_at = None;
                    self.y_plane.resize(w.saturating_mul(h), 0);
                    self.uv_plane.resize(w.saturating_mul(h / 2), 128);
                    self.aux_y_plane.clear();
                    self.aux_uv_plane.clear();
                    self.u_plane.clear();
                    self.v_plane.clear();
                    return Ok(());
                }
                Err(err) => {
                    info!(
                        reason = %err,
                        "VA-API HEVC encoder unavailable; falling back to H.264"
                    );
                    self.hevc_disabled = true;
                }
            }
        }

        let effective_avc444 = want_vaapi
            && !self.avc444_disabled
            && self.codec_pref.allows_avc444()
            && matches!(
                requested_mode,
                ActiveCodecMode::Avc444 | ActiveCodecMode::Hevc420
            );

        if want_vaapi {
            let qp = quality_to_qp(self.quality);
            let vaapi_cfg = VaapiEncoderConfig {
                width: enc_w,
                height: if effective_avc444 { aux_h } else { enc_h },
                fps: 60,
                qp,
                bitrate_bps: quality_to_bitrate_bps(self.quality),
                rate_control: VaapiRateControl::Cqp,
            };
            let vaapi_res = if effective_avc444 {
                VaapiH264Encoder::new_avc444(vaapi_cfg)
            } else {
                VaapiH264Encoder::new(vaapi_cfg)
            };
            match vaapi_res {
                Ok(vaapi_enc) => {
                    let info = vaapi_enc.info().clone();
                    info!(
                        device = %info.device_path,
                        vendor = %info.vendor,
                        width = enc_w,
                        height = enc_h,
                        coded_height = vaapi_cfg.height,
                        avc444 = effective_avc444,
                        qp,
                        "Initialized VA-API hardware H.264 encoder"
                    );
                    self.encoder = Some(H264EncoderBackend::Vaapi(Box::new(vaapi_enc)));
                    self.encoded_size = (enc_w, enc_h);
                    self.encoded_mode = if effective_avc444 {
                        ActiveCodecMode::Avc444
                    } else {
                        ActiveCodecMode::Avc420
                    };
                    self.last_frame_hash = None;
                    self.last_keyframe_at = None;
                    let main_h = if effective_avc444 { aux_h_usize } else { h };
                    self.y_plane.resize(w.saturating_mul(main_h), 0);
                    self.uv_plane.resize(w.saturating_mul(main_h / 2), 128);
                    if effective_avc444 {
                        self.aux_y_plane.resize(w.saturating_mul(aux_h_usize), 128);
                        self.aux_uv_plane
                            .resize(w.saturating_mul(aux_h_usize / 2), 128);
                    } else {
                        self.aux_y_plane.clear();
                        self.aux_uv_plane.clear();
                    }
                    self.u_plane.clear();
                    self.v_plane.clear();
                    return Ok(());
                }
                Err(err) => {
                    info!(
                        reason = %err,
                        "VA-API H.264 encoder unavailable; falling back to OpenH264 AVC420 software encoder"
                    );
                    self.vaapi_disabled = true;
                }
            }
        }

        self.init_openh264_encoder(enc_w, enc_h)
    }

    /// Initializes the `OpenH264` software fallback encoder (`AVC420` only, since `OpenH264`
    /// does not expose manual `ref_pic_list_modification(curr - 2)` for single-stream `AVC444`).
    fn init_openh264_encoder(&mut self, enc_w: u16, enc_h: u16) -> Result<()> {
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
        let main_enc = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("initializing OpenH264 encoder")?;

        self.encoder = Some(H264EncoderBackend::OpenH264(Box::new(main_enc)));
        self.encoded_size = (enc_w, enc_h);
        self.encoded_mode = ActiveCodecMode::Avc420;
        self.last_frame_hash = None;
        self.last_keyframe_at = None;

        let w = usize::from(enc_w);
        let h = usize::from(enc_h);
        let chroma_len = (w / 2).saturating_mul(h / 2);
        self.y_plane.resize(w.saturating_mul(h), 0);
        self.u_plane.resize(chroma_len, 128);
        self.v_plane.resize(chroma_len, 128);
        self.uv_plane.clear();
        self.aux_y_plane.clear();
        self.aux_uv_plane.clear();
        Ok(())
    }

    /// Scales, letterboxes, and converts `frame` to full-range BT.709 YUV (`HEVC420`, `AVC444`,
    /// or `AVC420`) and encodes Annex-B bitstream(s), returning `Ok(None)` when unchanged.
    fn encode_frame_video(
        &mut self,
        frame: &RawVideoFrame<'_>,
        enc_w: u16,
        enc_h: u16,
        keyframe: KeyframeTrigger,
        codec_mode: ActiveCodecMode,
        target_qp: u8,
    ) -> Result<Option<EncodedEgfxPayload>> {
        self.ensure_encoder(enc_w, enc_h, codec_mode)?;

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

        let using_vaapi_hevc = matches!(self.encoder, Some(H264EncoderBackend::VaapiHevc(_)));
        if using_vaapi_hevc {
            match self.encode_vaapi_from_raw(
                frame,
                enc_w,
                enc_h,
                is_bgra,
                keyframe,
                ActiveCodecMode::Hevc420,
                target_qp,
            ) {
                Ok(payload) => return Ok(payload),
                Err(err) => {
                    warn!(
                        error = %err,
                        "VA-API HEVC encode failed; hot-falling back to H.264"
                    );
                    self.hevc_disabled = true;
                    self.encoder = None;
                    let fallback = if !self.avc444_disabled && self.codec_pref.allows_avc444() {
                        ActiveCodecMode::Avc444
                    } else {
                        ActiveCodecMode::Avc420
                    };
                    return self.encode_frame_video(
                        frame,
                        enc_w,
                        enc_h,
                        KeyframeTrigger::Explicit,
                        fallback,
                        target_qp,
                    );
                }
            }
        }

        let using_vaapi = matches!(self.encoder, Some(H264EncoderBackend::Vaapi(_)));
        if using_vaapi {
            let vaapi_res = self.encode_vaapi_from_raw(
                frame,
                enc_w,
                enc_h,
                is_bgra,
                keyframe,
                self.encoded_mode,
                target_qp,
            );
            match vaapi_res {
                Ok(payload) => return Ok(payload),
                Err(err) => {
                    warn!(
                        error = %err,
                        "VA-API H.264 encode failed; hot-falling back to OpenH264 AVC420"
                    );
                    self.vaapi_disabled = true;
                    self.encoder = None;
                    self.init_openh264_encoder(enc_w, enc_h)?;
                    return self.encode_openh264_from_raw(
                        frame,
                        enc_w,
                        enc_h,
                        KeyframeTrigger::Explicit,
                    );
                }
            }
        }

        self.encode_openh264_from_raw(frame, enc_w, enc_h, keyframe)
    }

    /// Converts `frame` to NV12 (single `HEVC420` / `AVC420` or interleaved `AVC444`)
    /// and encodes via VA-API.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn encode_vaapi_from_raw(
        &mut self,
        frame: &RawVideoFrame<'_>,
        enc_w: u16,
        enc_h: u16,
        is_bgra: bool,
        keyframe: KeyframeTrigger,
        mode: ActiveCodecMode,
        target_qp: u8,
    ) -> Result<Option<EncodedEgfxPayload>> {
        let src_w = usize::from(frame.src_width);
        let src_h = usize::from(frame.src_height);
        let w = usize::from(enc_w);
        let h = usize::from(enc_h);

        let frame_hash = if mode == ActiveCodecMode::Avc444 {
            let aux_h = usize::from(enc_h.div_ceil(16).saturating_mul(16));
            convert_scaled_rgba_to_avc444_nv12(
                frame.bytes,
                src_w,
                src_h,
                frame.stride,
                w,
                h,
                is_bgra,
                &self.scale_map,
                &mut Avc444Nv12Mut {
                    main_y: &mut self.y_plane,
                    main_uv: &mut self.uv_plane,
                    aux_y: &mut self.aux_y_plane,
                    aux_uv: &mut self.aux_uv_plane,
                },
            )
            .map_err(|err| anyhow::anyhow!(err))?;
            if aux_h > h {
                edge_pad_rows(&mut self.y_plane, w, h, aux_h);
                edge_pad_rows(&mut self.uv_plane, w, h / 2, aux_h / 2);
            }
            fingerprint_slices(&[
                &self.y_plane,
                &self.uv_plane,
                &self.aux_y_plane,
                &self.aux_uv_plane,
            ])
        } else {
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
            fingerprint_slices(&[&self.y_plane, &self.uv_plane])
        };

        if !keyframe.bypass_dedup() && self.last_frame_hash == Some(frame_hash) {
            return Ok(None);
        }

        let encode_idr = keyframe.encode_idr();
        let payload = match (mode, self.encoder.as_mut()) {
            (ActiveCodecMode::Hevc420, Some(H264EncoderBackend::VaapiHevc(hevc_va))) => {
                let (bitstream, is_keyframe) = hevc_va
                    .encode_nv12_with_qp(&self.y_plane, &self.uv_plane, encode_idr, Some(target_qp))
                    .map_err(|err| anyhow::anyhow!(err))?;
                if bitstream.is_empty() {
                    warn!("VA-API HEVC returned empty bitstream; forcing next keyframe");
                    self.request_keyframe();
                    return Ok(None);
                }
                EncodedEgfxPayload::Hevc420 {
                    bitstream,
                    is_keyframe,
                }
            }
            (ActiveCodecMode::Avc444, Some(H264EncoderBackend::Vaapi(main_va))) => {
                let (luma, chroma) = main_va
                    .encode_nv12_avc444_pair(
                        &self.y_plane,
                        &self.uv_plane,
                        &self.aux_y_plane,
                        &self.aux_uv_plane,
                        encode_idr,
                        Some(target_qp),
                    )
                    .map_err(|err| anyhow::anyhow!(err))?;
                if luma.is_empty() || chroma.is_empty() {
                    warn!(
                        luma_bytes = luma.len(),
                        chroma_bytes = chroma.len(),
                        "VA-API AVC444 returned empty subframe; forcing next keyframe"
                    );
                    self.request_keyframe();
                    return Ok(None);
                }
                EncodedEgfxPayload::Avc444 { luma, chroma }
            }
            (ActiveCodecMode::Avc420, Some(H264EncoderBackend::Vaapi(main_va))) => {
                let main_bytes = main_va
                    .encode_nv12_with_qp(&self.y_plane, &self.uv_plane, encode_idr, Some(target_qp))
                    .map_err(|err| anyhow::anyhow!(err))?;
                if main_bytes.is_empty() {
                    warn!("VA-API AVC420 returned empty bitstream; forcing next keyframe");
                    self.request_keyframe();
                    return Ok(None);
                }
                EncodedEgfxPayload::Avc420(main_bytes)
            }
            _ => anyhow::bail!("missing matching VA-API encoder for mode {mode:?}"),
        };

        self.last_frame_hash = Some(frame_hash);
        Ok(Some(payload))
    }

    /// Converts `frame` to planar I420 and encodes single-stream `AVC420` via `OpenH264`.
    fn encode_openh264_from_raw(
        &mut self,
        frame: &RawVideoFrame<'_>,
        enc_w: u16,
        enc_h: u16,
        keyframe: KeyframeTrigger,
    ) -> Result<Option<EncodedEgfxPayload>> {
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

        if !keyframe.bypass_dedup() && self.last_frame_hash == Some(frame_hash) {
            return Ok(None);
        }

        let main_yuv = YUVSlices::new(
            (&self.y_plane, &self.u_plane, &self.v_plane),
            (w, h),
            (w, w / 2, w / 2),
        );
        let Some(H264EncoderBackend::OpenH264(main_enc)) = self.encoder.as_mut() else {
            anyhow::bail!("missing OpenH264 encoder");
        };
        if keyframe.encode_idr() {
            main_enc.force_intra_frame();
        }
        let main_bytes = main_enc
            .encode(&main_yuv)
            .context("encoding OpenH264 primary frame")?
            .to_vec();
        if main_bytes.is_empty() {
            warn!("OpenH264 returned empty bitstream; forcing next keyframe");
            self.request_keyframe();
            return Ok(None);
        }

        self.last_frame_hash = Some(frame_hash);
        Ok(Some(EncodedEgfxPayload::Avc420(main_bytes)))
    }
}

/// Repeats the last active row (`src_rows - 1`) into rows `src_rows..dst_rows` of `plane`.
fn edge_pad_rows(plane: &mut [u8], row_stride: usize, src_rows: usize, dst_rows: usize) {
    if src_rows == 0 || dst_rows <= src_rows || row_stride == 0 {
        return;
    }
    let src_start = src_rows.saturating_sub(1).saturating_mul(row_stride);
    let src_end = src_start.saturating_add(row_stride);
    if plane.len() < dst_rows.saturating_mul(row_stride) {
        return;
    }
    for row in src_rows..dst_rows {
        let dst_start = row.saturating_mul(row_stride);
        plane.copy_within(src_start..src_end, dst_start);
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
    fn adaptive_qp_steps_up_on_congestion_and_recovers_when_smooth() {
        let mut ctrl = AdaptiveQpController::new(24, true);
        assert_eq!(ctrl.current_qp(), 24);
        assert_eq!(ctrl.observe(95.0, 0), 26);
        assert_eq!(ctrl.observe(20.0, 1), 28);
        for _ in 0..14 {
            assert_eq!(ctrl.observe(15.0, 1), 28);
        }
        assert_eq!(ctrl.observe(15.0, 1), 27);

        let mut static_ctrl = AdaptiveQpController::new(24, false);
        assert_eq!(static_ctrl.observe(200.0, 5), 24);
    }

    #[test]
    fn encodes_bgra_frame_to_annex_b_h264_and_skips_duplicates() {
        for enable_vaapi in [false, true] {
            for use_avc444 in [false, true] {
                let mode = if use_avc444 {
                    ActiveCodecMode::Avc444
                } else {
                    ActiveCodecMode::Avc420
                };
                let mut submitter = EgfxH264Submitter::new_with_options(
                    SharedEgfxState::new(),
                    75,
                    true,
                    enable_vaapi,
                    use_avc444,
                    VideoCodecPreference::Avc444,
                );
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
                    .encode_frame_video(&raw, width, height, KeyframeTrigger::Explicit, mode, 24)
                    .expect("encoder should encode 64x64 frame")
                    .expect("keyframe should emit bitstream");
                let expect_avc444 = use_avc444 && submitter.backend_name() == "vaapi";
                match encoded {
                    EncodedEgfxPayload::Avc420(bytes) => {
                        assert!(!expect_avc444);
                        assert!(
                            bytes.starts_with(&[0, 0, 0, 1]) || bytes.starts_with(&[0, 0, 1]),
                            "expected Annex-B H.264 NAL start code"
                        );
                    }
                    EncodedEgfxPayload::Avc444 { luma, chroma } => {
                        assert!(expect_avc444);
                        assert!(luma.starts_with(&[0, 0, 0, 1]) || luma.starts_with(&[0, 0, 1]));
                        assert!(
                            chroma.starts_with(&[0, 0, 0, 1]) || chroma.starts_with(&[0, 0, 1])
                        );
                    }
                    EncodedEgfxPayload::Hevc420 { .. } => {
                        panic!("unexpected HEVC payload for AVC444/AVC420 test");
                    }
                }
                // Identical non-keyframe should be skipped cleanly on both VA-API and OpenH264.
                assert!(
                    submitter
                        .encode_frame_video(&raw, width, height, KeyframeTrigger::None, mode, 24)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn edge_pad_rows_repeats_last_row_for_non_16_aligned_heights() {
        let stride = 8usize;
        let src_rows = 4usize;
        let dst_rows = 7usize;
        let mut plane = vec![0u8; stride * dst_rows];
        for r in 0..src_rows {
            let start = r * stride;
            for c in 0..stride {
                plane[start + c] = u8::try_from(r * 10 + c).unwrap();
            }
        }
        edge_pad_rows(&mut plane, stride, src_rows, dst_rows);
        let expected_last = &plane[(src_rows - 1) * stride..src_rows * stride].to_vec();
        for r in src_rows..dst_rows {
            assert_eq!(
                &plane[r * stride..(r + 1) * stride],
                expected_last.as_slice(),
                "padded row {r} should repeat row {}",
                src_rows - 1
            );
        }
        // Edge no-ops must never panic.
        edge_pad_rows(&mut plane, stride, 0, dst_rows);
        edge_pad_rows(&mut plane, stride, dst_rows, dst_rows);
        edge_pad_rows(&mut plane, 0, src_rows, dst_rows);
    }

    #[test]
    fn encodes_non_16_aligned_avc444_delta_frames_and_falls_back_on_openh264() {
        // 128x104 has height % 16 == 8 (same alignment class as 1920x1080 -> aux_h = 1088).
        let width = 128u16;
        let height = 104u16;
        let stride = usize::from(width) * 4;
        let mut frame = vec![0u8; stride * usize::from(height)];

        for enable_vaapi in [false, true] {
            let mut submitter = EgfxH264Submitter::new_with_options(
                SharedEgfxState::new(),
                75,
                true,
                enable_vaapi,
                true,
                VideoCodecPreference::Avc444,
            );

            for step in 0u8..4 {
                for (idx, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    px[0] = u8::try_from((idx + usize::from(step) * 37) % 251).unwrap_or(0);
                    px[1] = step.wrapping_mul(53);
                    px[2] = 200u8.wrapping_sub(step.wrapping_mul(41));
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
                let trigger = if step == 0 {
                    KeyframeTrigger::Explicit
                } else {
                    KeyframeTrigger::None
                };
                let payload = submitter
                    .encode_frame_video(&raw, width, height, trigger, ActiveCodecMode::Avc444, 24)
                    .expect("non-16-aligned encode should succeed")
                    .expect("distinct frame should emit bitstream");

                if enable_vaapi && submitter.backend_name() == "vaapi" {
                    assert!(
                        matches!(payload, EncodedEgfxPayload::Avc444 { .. }),
                        "VA-API should emit single-stream AVC444 on step {step}"
                    );
                } else {
                    // OpenH264 must never emit dual un-interleaved AVC444 streams.
                    assert!(
                        matches!(payload, EncodedEgfxPayload::Avc420(_)),
                        "OpenH264 fallback must stay on AVC420 on step {step}"
                    );
                }
            }
        }
    }

    #[test]
    fn preferred_capabilities_advertises_v11_hevc_and_v10_fallbacks() {
        let handler = FerrdpGfxHandler {
            shared: SharedEgfxState::new(),
        };
        let caps = handler.preferred_capabilities();
        assert!(matches!(caps.first(), Some(CapabilitySet::V11_5 { .. })));
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V11_3 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V11_2 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_7 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_6 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_5 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_4 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_3 { .. }))
        );
        assert!(
            caps.iter()
                .any(|c| matches!(c, CapabilitySet::V10_2 { .. }))
        );
        assert!(caps.iter().any(|c| matches!(c, CapabilitySet::V10 { .. })));
        assert!(caps.iter().any(|c| matches!(c, CapabilitySet::V8_1 { .. })));
        assert!(matches!(caps.last(), Some(CapabilitySet::V8 { .. })));
    }

    #[test]
    fn hevc_bitmap_stream_encodes_nal_size_table_and_v11_frame_attributes() {
        use ironrdp_egfx::pdu::{encode_hevc_bitmap_stream, split_annex_b_nal_sizes};

        // Synthetic 3-NAL HEVC Annex-B bitstream: VPS (6 B) + SPS (7 B) + IDR (8 B) = 21 B.
        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xAA]);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xBB, 0xCC]);

        let sizes = split_annex_b_nal_sizes(&annex_b).expect("valid Annex-B sizes");
        assert_eq!(sizes, vec![6, 7, 8]);

        let regions = [Avc420Region::full_frame(1920, 1080, 24)];
        let v11_2 =
            encode_hevc_bitmap_stream(&regions, &annex_b, false, true).expect("V11.2 HEVC stream");
        let v11_5_kf = encode_hevc_bitmap_stream(&regions, &annex_b, true, true)
            .expect("V11.5 keyframe HEVC stream");
        let v11_5_p = encode_hevc_bitmap_stream(&regions, &annex_b, true, false)
            .expect("V11.5 P-frame HEVC stream");

        // Metablock for 1 region = 4 + 8 + 2 = 14 bytes; cbNalSizes = 4; table = 12 bytes.
        let header_prefix = 14 + 4 + 12;
        assert_eq!(v11_2.len(), header_prefix + annex_b.len());
        assert_eq!(v11_5_kf.len(), header_prefix + 1 + annex_b.len());
        assert_eq!(v11_5_p.len(), header_prefix + 1 + annex_b.len());

        // Check cbNalSizes == 12 (3 NALs * 4 bytes) and each entry.
        assert_eq!(&v11_5_kf[14..18], &12u32.to_le_bytes());
        assert_eq!(&v11_5_kf[18..22], &6u32.to_le_bytes());
        assert_eq!(&v11_5_kf[22..26], &7u32.to_le_bytes());
        assert_eq!(&v11_5_kf[26..30], &8u32.to_le_bytes());
        // Check frameAttributes byte for V11.3/V11.5.
        assert_eq!(v11_5_kf[30], 0x01);
        assert_eq!(v11_5_p[30], 0x00);
        assert_eq!(&v11_5_kf[31..], annex_b.as_slice());
        assert_eq!(&v11_2[30..], annex_b.as_slice());

        // Reject invalid non-Annex-B payloads.
        assert!(encode_hevc_bitmap_stream(&regions, &[1, 2, 3, 4], true, true).is_none());
        assert!(encode_hevc_bitmap_stream(&regions, &[], true, true).is_none());
    }

    #[test]
    fn encodes_hevc_frames_when_vaapi_hevc_is_available_and_parses_codec_pref() {
        assert_eq!(
            VideoCodecPreference::parse("auto"),
            VideoCodecPreference::Auto
        );
        assert_eq!(
            VideoCodecPreference::parse("HEVC"),
            VideoCodecPreference::Hevc
        );
        assert_eq!(
            VideoCodecPreference::parse("h265"),
            VideoCodecPreference::Hevc
        );
        assert_eq!(
            VideoCodecPreference::parse("avc444"),
            VideoCodecPreference::Avc444
        );
        assert_eq!(
            VideoCodecPreference::parse("avc420"),
            VideoCodecPreference::Avc420
        );

        let width = 128u16;
        let height = 104u16;
        let stride = usize::from(width) * 4;
        let mut frame = vec![0u8; stride * usize::from(height)];
        for (idx, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = u8::try_from(idx % 251).unwrap_or(0);
            px[1] = 120;
            px[2] = 60;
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

        let mut submitter = EgfxH264Submitter::new_with_options(
            SharedEgfxState::new(),
            75,
            true,
            true,
            true,
            VideoCodecPreference::Auto,
        );
        let payload = submitter
            .encode_frame_video(
                &raw,
                width,
                height,
                KeyframeTrigger::Explicit,
                ActiveCodecMode::Hevc420,
                24,
            )
            .expect("HEVC or fallback encode should succeed")
            .expect("keyframe should emit bitstream");
        if matches!(submitter.encoder, Some(H264EncoderBackend::VaapiHevc(_))) {
            assert!(
                matches!(
                    payload,
                    EncodedEgfxPayload::Hevc420 {
                        is_keyframe: true,
                        ..
                    }
                ),
                "VA-API HEVC backend must emit Hevc420 keyframe payload"
            );
            // Duplicate frame skips cleanly.
            assert!(
                submitter
                    .encode_frame_video(
                        &raw,
                        width,
                        height,
                        KeyframeTrigger::None,
                        ActiveCodecMode::Hevc420,
                        24,
                    )
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn periodic_keyframe_skips_idle_frames_and_explicit_request_bypasses_dedup() {
        let width = 64u16;
        let height = 64u16;
        let stride = usize::from(width) * 4;
        let mut frame = vec![0x20u8; stride * usize::from(height)];
        let mut submitter = EgfxH264Submitter::new_with_options(
            SharedEgfxState::new(),
            75,
            false,
            false,
            false,
            VideoCodecPreference::Avc420,
        );

        let raw = RawVideoFrame {
            src_width: width,
            src_height: height,
            dst_width: width,
            dst_height: height,
            pixel_format: PixelFormat::BgrX32,
            bytes: &frame,
            stride,
        };
        assert_eq!(submitter.keyframe_trigger(true), KeyframeTrigger::Explicit);
        assert!(
            submitter
                .encode_frame_video(
                    &raw,
                    width,
                    height,
                    KeyframeTrigger::Explicit,
                    ActiveCodecMode::Avc420,
                    24,
                )
                .unwrap()
                .is_some()
        );
        submitter.last_keyframe_at = Instant::now().checked_sub(PERIODIC_KEYFRAME_INTERVAL);
        assert_eq!(submitter.keyframe_trigger(false), KeyframeTrigger::Periodic);

        // Periodic refresh must NOT transmit redundant frames while the desktop is idle.
        assert!(
            submitter
                .encode_frame_video(
                    &raw,
                    width,
                    height,
                    KeyframeTrigger::Periodic,
                    ActiveCodecMode::Avc420,
                    24,
                )
                .unwrap()
                .is_none()
        );

        // Explicit keyframe request (e.g. SuppressOutput resume) must bypass duplicate skipping.
        submitter.request_keyframe();
        assert_eq!(submitter.keyframe_trigger(false), KeyframeTrigger::Explicit);
        assert!(
            submitter
                .encode_frame_video(
                    &raw,
                    width,
                    height,
                    KeyframeTrigger::Explicit,
                    ActiveCodecMode::Avc420,
                    24,
                )
                .unwrap()
                .is_some()
        );

        // Periodic refresh emits an IDR keyframe as soon as pixels actually change.
        frame[0] = 0xE0;
        let changed = RawVideoFrame {
            src_width: width,
            src_height: height,
            dst_width: width,
            dst_height: height,
            pixel_format: PixelFormat::BgrX32,
            bytes: &frame,
            stride,
        };
        assert!(
            submitter
                .encode_frame_video(
                    &changed,
                    width,
                    height,
                    KeyframeTrigger::Periodic,
                    ActiveCodecMode::Avc420,
                    24,
                )
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn reset_surface_recreates_egfx_surface_and_bypasses_stale_backpressure() {
        use ironrdp_core::Encode as _;
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitySet, GfxPdu};

        let shared = SharedEgfxState::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut factory = FerrdpGfxFactory::new(shared.clone());
        factory.set_sender(tx);
        let handler: Box<dyn GraphicsPipelineHandler> = Box::new(FerrdpGfxHandler {
            shared: shared.clone(),
        });
        let handle = Arc::new(Mutex::new(GraphicsPipelineServer::new(handler)));
        shared.attach_server(Arc::clone(&handle));

        // Negotiate V10_6 capabilities so AVC420/AVC444 is ready on channel_id = 7.
        {
            let mut gfx = handle.lock().unwrap();
            let _ = gfx.start(7).unwrap();
            let adv = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::empty(),
                },
            ]));
            let mut buf = vec![0u8; adv.size()];
            let mut cur = ironrdp_core::WriteCursor::new(&mut buf);
            adv.encode(&mut cur).unwrap();
            let _ = gfx.process(7, &buf).unwrap();
        }

        let mut submitter = EgfxH264Submitter::new_with_options(
            shared,
            75,
            false,
            false,
            false,
            VideoCodecPreference::Avc420,
        );

        let prep1 = submitter
            .prepare_submission(640, 480)
            .expect("initial submission should allocate surface 0");
        assert_eq!(prep1.surface_id, 0);
        assert!(prep1.needs_keyframe);
        assert!(!prep1.setup_dvc_messages.is_empty());

        // Simulate client stopping ACKs while minimized (fill in-flight window to trigger backpressure).
        {
            let mut gfx = handle.lock().unwrap();
            gfx.set_max_frames_in_flight(1);
            let reg = Avc420Region::full_frame(640, 480, 24);
            let _ = gfx.send_avc420_frame(0, &[0, 0, 0, 1, 0x65], &[reg], 1);
            let backpressured = gfx.should_backpressure();
            drop(gfx);
            assert!(backpressured);
        }
        assert!(matches!(
            submitter.prepare_submission(640, 480),
            Err(SubmitOutcome::Deferred)
        ));

        // Resetting the surface (e.g. on SuppressOutput resume) must bypass stale backpressure,
        // emit DeleteSurface + ResetGraphics + CreateSurface(1) + MapSurfaceToOutput(1), and
        // force a fresh IDR keyframe.
        submitter.reset_surface();
        assert!(submitter.has_pending_surface_reset());
        let prep2 = submitter
            .prepare_submission(640, 480)
            .expect("surface reset must proceed despite stale backpressure");
        assert_eq!(prep2.surface_id, 1);
        assert!(prep2.needs_keyframe);
        assert!(prep2.setup_dvc_messages.len() >= 4);
        assert!(!submitter.has_pending_surface_reset());
    }
}
