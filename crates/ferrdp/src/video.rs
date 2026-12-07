// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::cell::RefCell;
use std::num::{NonZeroU16, NonZeroUsize};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Once, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use ironrdp_server::{BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat};
use libspa::param::video::{VideoFormat, VideoInfoRaw};
use libspa::pod::{ChoiceValue, Pod, Property, PropertyFlags, Value, ValueArray};
use libspa::support::system::IoFlags;
use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes};
use pipewire as pw;
use pw::properties::properties;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::cursor::CursorCache;
use crate::egfx::{EgfxH264Submitter, EgfxWakeEvent, RawVideoFrame, SubmitOutcome};
use crate::eis::PointerMappingState;

/// Ensures `pipewire::init()` is invoked once per process for video capture.
static PW_VIDEO_INIT: Once = Once::new();

/// Atomic wake bit set when EGFX capability negotiation becomes ready.
const WAKE_READY: u8 = 1 << 0;
/// Atomic wake bit set when the client acknowledges an EGFX H.264 frame.
const WAKE_ACK: u8 = 1 << 1;

/// Control command sent over `pw::channel` to quit the `PipeWire` video mainloop.
enum VideoControl {
    /// Exit the `PipeWire` video mainloop cleanly.
    Stop,
}

/// Captures raw RGBA/BGRA frames from a `PipeWire` screencast node on a dedicated
/// thread and pushes `DisplayUpdate`s into `ironrdp-server`.
pub struct PipeWireVideoCapture {
    /// Control channel sending [`VideoControl::Stop`] to terminate the capture thread.
    stop_tx: pw::channel::Sender<VideoControl>,
    /// Join handle for the `PipeWire` video capture thread.
    thread: Option<JoinHandle<()>>,
}

impl PipeWireVideoCapture {
    /// Spawns a dedicated `PipeWire` screencast capture thread at origin `(0, 0)`.
    pub fn start(
        pipewire_fd: OwnedFd,
        node_id: u32,
        updates_tx: mpsc::Sender<DisplayUpdate>,
        target_size: Arc<RwLock<DesktopSize>>,
        suppressed: Arc<AtomicBool>,
        pointer_mapping: Arc<RwLock<PointerMappingState>>,
        egfx: Option<EgfxH264Submitter>,
    ) -> Result<Self> {
        Self::start_on_output(
            pipewire_fd,
            node_id,
            (0, 0),
            updates_tx,
            target_size,
            suppressed,
            pointer_mapping,
            egfx,
        )
    }

    /// Spawns a dedicated `PipeWire` screencast capture thread mapped at virtual desktop `origin`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_on_output(
        pipewire_fd: OwnedFd,
        node_id: u32,
        origin: (u16, u16),
        updates_tx: mpsc::Sender<DisplayUpdate>,
        target_size: Arc<RwLock<DesktopSize>>,
        suppressed: Arc<AtomicBool>,
        pointer_mapping: Arc<RwLock<PointerMappingState>>,
        egfx: Option<EgfxH264Submitter>,
    ) -> Result<Self> {
        PW_VIDEO_INIT.call_once(pw::init);

        let (control_tx, control_rx) = pw::channel::channel::<VideoControl>();
        // Use a lock-free non-blocking UnixDatagram + AtomicU8 bitmask for EGFX wakeups
        // instead of `pw::channel`. `pipewire::channel::Receiver::attach` holds an internal
        // mutex while running its callback, which would AB-BA deadlock against
        // `GfxServerHandle` when `on_frame_ack` signals while `submit_frame` runs.
        let (wake_reader, wake_writer) =
            UnixDatagram::pair().context("creating lock-free EGFX wakeup socketpair")?;
        wake_reader
            .set_nonblocking(true)
            .context("setting EGFX wakeup reader non-blocking")?;
        wake_writer
            .set_nonblocking(true)
            .context("setting EGFX wakeup writer non-blocking")?;
        let wake_flags = Arc::new(AtomicU8::new(0));
        if let Some(ref submitter) = egfx {
            let flags = Arc::clone(&wake_flags);
            submitter.set_wake_callback(Some(Arc::new(move |evt| {
                let bit = match evt {
                    EgfxWakeEvent::Ready => WAKE_READY,
                    EgfxWakeEvent::FrameAcked => WAKE_ACK,
                };
                if flags.fetch_or(bit, Ordering::Release) == 0 {
                    let _ = wake_writer.send(&[1u8]);
                }
            })));
        }
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name(format!("ferrdp_vid_{node_id}"))
            .spawn(move || {
                run_video_capture_loop(
                    pipewire_fd,
                    node_id,
                    origin,
                    updates_tx,
                    target_size,
                    &suppressed,
                    pointer_mapping,
                    egfx,
                    control_rx,
                    wake_reader,
                    wake_flags,
                    &ready_tx,
                );
            })
            .map_err(|e| anyhow!("spawning PipeWire video thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_tx: control_tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(anyhow!(err))
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("PipeWire video thread exited before ready"))
            }
        }
    }

    /// Signals the `PipeWire` mainloop to quit and joins the capture thread.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(VideoControl::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PipeWireVideoCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Latest deferred raw frame retained only while EGFX is negotiating or backpressured.
struct CachedFrame {
    /// Captured `PipeWire` source width in pixels.
    src_width: u16,
    /// Captured `PipeWire` source height in pixels.
    src_height: u16,
    /// Client-negotiated target output width in pixels.
    dst_width: u16,
    /// Client-negotiated target output height in pixels.
    dst_height: u16,
    /// Pixel format matching `data`.
    pixel_format: PixelFormat,
    /// Source row stride in bytes.
    stride: usize,
    /// Copied source pixel bytes retained until EGFX wakes and sends the frame.
    data: Vec<u8>,
}

/// Capture state shared on the `PipeWire` thread between stream callbacks and EGFX wakeups.
struct SharedCaptureState {
    /// Optional H.264 EGFX submitter when H.264 is enabled.
    egfx: Option<EgfxH264Submitter>,
    /// Deferred raw frame cached only while EGFX is negotiating or backpressured.
    cached_frame: Option<CachedFrame>,
    /// Set when a frame was deferred due to EGFX negotiation or backpressure.
    pending_egfx_frame: bool,
}

impl SharedCaptureState {
    /// Stores `raw` into the deferred frame cache, reusing an existing buffer when possible.
    fn cache_deferred(&mut self, raw: &RawVideoFrame<'_>) {
        if let Some(existing) = self.cached_frame.as_mut() {
            existing.src_width = raw.src_width;
            existing.src_height = raw.src_height;
            existing.dst_width = raw.dst_width;
            existing.dst_height = raw.dst_height;
            existing.pixel_format = raw.pixel_format;
            existing.stride = raw.stride;
            existing.data.clear();
            existing.data.extend_from_slice(raw.bytes);
        } else {
            self.cached_frame = Some(CachedFrame {
                src_width: raw.src_width,
                src_height: raw.src_height,
                dst_width: raw.dst_width,
                dst_height: raw.dst_height,
                pixel_format: raw.pixel_format,
                stride: raw.stride,
                data: raw.bytes.to_vec(),
            });
        }
    }
}

/// Per-stream listener state stored inside the `PipeWire` video callback context.
struct VideoListenerState {
    /// Display update channel feeding `ironrdp-server` (cursors and legacy bitmaps).
    updates_tx: mpsc::Sender<DisplayUpdate>,
    /// Client-negotiated target desktop size.
    target_size: Arc<RwLock<DesktopSize>>,
    /// Client output suppression flag.
    suppressed: Arc<AtomicBool>,
    /// Shared viewport metadata used by the EIS pointer mapper.
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    /// Shared frame cache and EGFX submitter on the `PipeWire` thread.
    shared: Rc<RefCell<SharedCaptureState>>,
    /// Native Linux cursor bitmap converter and LRU cache.
    cursor_cache: CursorCache,
    /// Monotonic capture start timestamp for EGFX frame timestamps.
    started_at: Instant,
    /// Negotiated `PipeWire` source frame width.
    width: u16,
    /// Negotiated `PipeWire` source frame height.
    height: u16,
    /// Negotiated `PipeWire` source pixel format.
    pixel_format: PixelFormat,
    /// Reusable buffer holding letterboxed frames when source and target sizes differ.
    scaled_buf: Vec<u8>,
    /// Output origin `(x, y)` inside the virtual desktop for multi-monitor bitmap placement.
    origin: (u16, u16),
}

/// Enqueues a full-frame `DisplayUpdate::Bitmap` for legacy/non-H.264 fallback clients.
fn send_bitmap_update(
    updates_tx: &mpsc::Sender<DisplayUpdate>,
    origin: (u16, u16),
    width: u16,
    height: u16,
    pixel_format: PixelFormat,
    stride: usize,
    pixels: &[u8],
) {
    let (Some(w), Some(h), Some(nz_stride)) = (
        NonZeroU16::new(width),
        NonZeroU16::new(height),
        NonZeroUsize::new(stride),
    ) else {
        return;
    };
    let update = DisplayUpdate::Bitmap(BitmapUpdate {
        x: origin.0,
        y: origin.1,
        width: w,
        height: h,
        format: pixel_format,
        data: Bytes::copy_from_slice(pixels),
        stride: nz_stride,
    });
    let _ = updates_tx.try_send(update);
}

/// Maps a `libspa` `VideoFormat` to an `ironrdp_server::PixelFormat`.
const fn spa_video_to_pixel_format(fmt: VideoFormat) -> Option<PixelFormat> {
    match fmt {
        VideoFormat::BGRx => Some(PixelFormat::BgrX32),
        VideoFormat::BGRA => Some(PixelFormat::BgrA32),
        VideoFormat::RGBx => Some(PixelFormat::RgbX32),
        VideoFormat::RGBA => Some(PixelFormat::RgbA32),
        _ => None,
    }
}

/// Serializes the negotiated raw video format pod advertised to `PipeWire`.
fn build_video_format_pod() -> Result<Vec<u8>, String> {
    let format_choice = Value::Choice(ChoiceValue::Id(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Enum {
            default: libspa::utils::Id(VideoFormat::BGRx.as_raw()),
            alternatives: vec![
                libspa::utils::Id(VideoFormat::BGRx.as_raw()),
                libspa::utils::Id(VideoFormat::BGRA.as_raw()),
                libspa::utils::Id(VideoFormat::RGBx.as_raw()),
                libspa::utils::Id(VideoFormat::RGBA.as_raw()),
            ],
        },
    )));

    let size_choice = Value::Choice(ChoiceValue::Rectangle(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: Rectangle {
                width: 1920,
                height: 1080,
            },
            min: Rectangle {
                width: 1,
                height: 1,
            },
            max: Rectangle {
                width: 8192,
                height: 8192,
            },
        },
    )));

    let fps_choice = Value::Choice(ChoiceValue::Fraction(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: Fraction { num: 60, denom: 1 },
            min: Fraction { num: 0, denom: 1 },
            max: Fraction { num: 60, denom: 1 },
        },
    )));

    let obj = libspa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property {
                key: libspa::param::format::FormatProperties::MediaType.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Id(libspa::utils::Id(
                    libspa::param::format::MediaType::Video.as_raw(),
                )),
            },
            Property {
                key: libspa::param::format::FormatProperties::MediaSubtype.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Id(libspa::utils::Id(
                    libspa::param::format::MediaSubtype::Raw.as_raw(),
                )),
            },
            Property {
                key: libspa::param::format::FormatProperties::VideoFormat.as_raw(),
                flags: PropertyFlags::empty(),
                value: format_choice,
            },
            Property {
                key: libspa::param::format::FormatProperties::VideoSize.as_raw(),
                flags: PropertyFlags::empty(),
                value: size_choice,
            },
            Property {
                key: libspa::param::format::FormatProperties::VideoFramerate.as_raw(),
                flags: PropertyFlags::empty(),
                value: fps_choice,
            },
        ],
    };

    // Keep ValueArray referenced only if needed by future modifiers.
    let _ = ValueArray::Id(Vec::new());

    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("serializing PipeWire video format pod: {e:?}"))
}

/// Converts a viewport dimension `usize` into `u32`, saturating at `u32::MAX`.
fn dim_to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Returns the wrapping 32-bit millisecond elapsed timestamp since `started_at`.
fn elapsed_ms_u32(started_at: Instant) -> u32 {
    u32::try_from(started_at.elapsed().as_millis() & 0xFFFF_FFFF).unwrap_or(0)
}

/// Handles `PipeWire` format negotiation, requests `SPA_META_Cursor`, and updates EIS viewport state.
fn handle_param_changed(
    stream: &pw::stream::Stream,
    state: &mut VideoListenerState,
    id: u32,
    param: Option<&Pod>,
) {
    if id != libspa::param::ParamType::Format.as_raw() {
        return;
    }
    let Some(param) = param else {
        return;
    };
    let mut info = VideoInfoRaw::new();
    if info.parse(param).is_err() {
        return;
    }
    let Some(pixfmt) = spa_video_to_pixel_format(info.format()) else {
        warn!(format = ?info.format(), "Unsupported PipeWire video pixel format");
        return;
    };
    let rect = info.size();
    let width = u16::try_from(rect.width).unwrap_or(0);
    let height = u16::try_from(rect.height).unwrap_or(0);
    if width == 0 || height == 0 {
        return;
    }
    state.width = width;
    state.height = height;
    state.pixel_format = pixfmt;

    let cursor_meta_bytes = pw_cursor::build_cursor_meta_param().ok();
    let header_meta_bytes = pw_cursor::build_header_meta_param().ok();
    let mut meta_params: Vec<&Pod> = Vec::with_capacity(2);
    if let Some(ref bytes) = cursor_meta_bytes
        && let Some(pod) = Pod::from_bytes(bytes)
    {
        meta_params.push(pod);
    }
    if let Some(ref bytes) = header_meta_bytes
        && let Some(pod) = Pod::from_bytes(bytes)
    {
        meta_params.push(pod);
    }
    if !meta_params.is_empty()
        && let Err(err) = stream.update_params(&mut meta_params)
    {
        warn!(error = %err, "Failed requesting PipeWire cursor/header metadata");
    }

    let desktop = state
        .target_size
        .read()
        .map_or(DesktopSize { width, height }, |s| *s);
    let vp = compute_letterbox_rect(
        usize::from(width),
        usize::from(height),
        usize::from(desktop.width),
        usize::from(desktop.height),
    );
    if let Ok(mut map) = state.pointer_mapping.write() {
        map.stream_width = u32::from(desktop.width);
        map.stream_height = u32::from(desktop.height);
        map.viewport_x = dim_to_u32(vp.x);
        map.viewport_y = dim_to_u32(vp.y);
        map.viewport_width = dim_to_u32(vp.width);
        map.viewport_height = dim_to_u32(vp.height);
    }

    info!(
        src_width = width,
        src_height = height,
        dst_width = desktop.width,
        dst_height = desktop.height,
        viewport_x = vp.x,
        viewport_y = vp.y,
        viewport_w = vp.width,
        viewport_h = vp.height,
        format = ?pixfmt,
        "PipeWire video stream negotiated"
    );
}

/// Updates the shared EIS pointer viewport rectangle when the active letterbox changes.
fn update_pointer_viewport(
    pointer_mapping: &RwLock<PointerMappingState>,
    dst_w: u16,
    dst_h: u16,
    vp: ViewportRect,
) {
    let (vx, vy, vw, vh) = (
        dim_to_u32(vp.x),
        dim_to_u32(vp.y),
        dim_to_u32(vp.width),
        dim_to_u32(vp.height),
    );
    if let Ok(mut map) = pointer_mapping.write()
        && (map.viewport_x != vx
            || map.viewport_y != vy
            || map.viewport_width != vw
            || map.viewport_height != vh)
    {
        map.stream_width = u32::from(dst_w);
        map.stream_height = u32::from(dst_h);
        map.viewport_x = vx;
        map.viewport_y = vy;
        map.viewport_width = vw;
        map.viewport_height = vh;
    }
}

/// Sends a legacy bitmap update, letterboxing into `scaled_buf` only when source and target sizes differ.
fn emit_bitmap_fallback(
    updates_tx: &mpsc::Sender<DisplayUpdate>,
    origin: (u16, u16),
    raw: &RawVideoFrame<'_>,
    scaled_buf: &mut Vec<u8>,
) {
    let (out_slice, out_stride): (&[u8], usize) =
        if raw.dst_width == raw.src_width && raw.dst_height == raw.src_height {
            (raw.bytes, raw.stride)
        } else {
            scale_rgba_letterbox(
                raw.bytes,
                usize::from(raw.src_width),
                usize::from(raw.src_height),
                raw.stride,
                usize::from(raw.dst_width),
                usize::from(raw.dst_height),
                scaled_buf,
            );
            (
                scaled_buf.as_slice(),
                usize::from(raw.dst_width).saturating_mul(4),
            )
        };
    send_bitmap_update(
        updates_tx,
        origin,
        raw.dst_width,
        raw.dst_height,
        raw.pixel_format,
        out_stride,
        out_slice,
    );
}

/// Processes one dequeued `PipeWire` buffer, emitting cursor updates and H.264/bitmap frames.
fn handle_process_buffer(stream: &pw::stream::Stream, state: &mut VideoListenerState) {
    pw_cursor::with_dequeued_buffer(stream, |video_data, cursor_update| {
        if let Some(cursor_upd) = cursor_update {
            for display_upd in state.cursor_cache.process(cursor_upd) {
                let _ = state.updates_tx.try_send(display_upd);
            }
        }

        if state.suppressed.load(Ordering::Relaxed) || state.width == 0 || state.height == 0 {
            return;
        }

        let Some(video) = video_data else {
            return;
        };
        let stride = if video.stride > 0 {
            video.stride
        } else {
            usize::from(state.width).saturating_mul(4)
        };
        let required = stride.saturating_mul(usize::from(state.height));
        let Some(src_slice) = video.bytes.get(..required) else {
            return;
        };

        let target = state.target_size.read().map_or(
            DesktopSize {
                width: state.width,
                height: state.height,
            },
            |s| *s,
        );
        let dst_w = if target.width > 0 {
            target.width
        } else {
            state.width
        };
        let dst_h = if target.height > 0 {
            target.height
        } else {
            state.height
        };
        if dst_w == 0 || dst_h == 0 {
            return;
        }

        let vp = compute_letterbox_rect(
            usize::from(state.width),
            usize::from(state.height),
            usize::from(dst_w),
            usize::from(dst_h),
        );
        update_pointer_viewport(&state.pointer_mapping, dst_w, dst_h, vp);

        let raw = RawVideoFrame {
            src_width: state.width,
            src_height: state.height,
            dst_width: dst_w,
            dst_height: dst_h,
            pixel_format: state.pixel_format,
            bytes: src_slice,
            stride,
        };

        let ts_ms = elapsed_ms_u32(state.started_at);
        let mut shared = state.shared.borrow_mut();
        if let Some(egfx) = shared.egfx.as_mut() {
            match egfx.submit_frame(&raw, ts_ms) {
                SubmitOutcome::Sent => {
                    shared.pending_egfx_frame = false;
                    shared.cached_frame = None;
                    return;
                }
                SubmitOutcome::Deferred => {
                    shared.pending_egfx_frame = true;
                    shared.cache_deferred(&raw);
                    return;
                }
                SubmitOutcome::FallbackToBitmap => {
                    shared.pending_egfx_frame = false;
                    shared.cached_frame = None;
                }
            }
        }
        drop(shared);

        emit_bitmap_fallback(&state.updates_tx, state.origin, &raw, &mut state.scaled_buf);
    });
}

/// Drains lock-free EGFX wake notifications and flushes the latest deferred frame if needed.
fn handle_egfx_wake(
    reader: &UnixDatagram,
    wake_flags: &AtomicU8,
    suppressed: &AtomicBool,
    shared: &RefCell<SharedCaptureState>,
    updates_tx: &mpsc::Sender<DisplayUpdate>,
    origin: (u16, u16),
    started_at: Instant,
) {
    let mut buf = [0u8; 64];
    while reader.recv(&mut buf).is_ok() {}
    let flags = wake_flags.swap(0, Ordering::AcqRel);
    if flags == 0 || suppressed.load(Ordering::Relaxed) {
        return;
    }
    let mut state = shared.borrow_mut();
    let should_flush =
        (flags & WAKE_READY) != 0 || ((flags & WAKE_ACK) != 0 && state.pending_egfx_frame);
    if !should_flush {
        return;
    }

    let ts_ms = elapsed_ms_u32(started_at);
    let outcome = {
        let SharedCaptureState {
            egfx, cached_frame, ..
        } = &mut *state;
        let (Some(submitter), Some(frame)) = (egfx.as_mut(), cached_frame.as_ref()) else {
            return;
        };
        let raw = RawVideoFrame {
            src_width: frame.src_width,
            src_height: frame.src_height,
            dst_width: frame.dst_width,
            dst_height: frame.dst_height,
            pixel_format: frame.pixel_format,
            bytes: &frame.data,
            stride: frame.stride,
        };
        submitter.submit_frame(&raw, ts_ms)
    };

    match outcome {
        SubmitOutcome::Sent => {
            state.pending_egfx_frame = false;
            state.cached_frame = None;
        }
        SubmitOutcome::Deferred => {
            state.pending_egfx_frame = true;
        }
        SubmitOutcome::FallbackToBitmap => {
            state.pending_egfx_frame = false;
            let fallback = state.cached_frame.take();
            drop(state);
            if let Some(frame) = fallback {
                let raw = RawVideoFrame {
                    src_width: frame.src_width,
                    src_height: frame.src_height,
                    dst_width: frame.dst_width,
                    dst_height: frame.dst_height,
                    pixel_format: frame.pixel_format,
                    bytes: &frame.data,
                    stride: frame.stride,
                };
                let mut scaled_buf = Vec::new();
                emit_bitmap_fallback(updates_tx, origin, &raw, &mut scaled_buf);
            }
        }
    }
}

/// Connects `stream` to the screencast `node_id` advertising supported raw 32-bit video formats.
fn connect_video_stream(stream: &pw::stream::StreamBox<'_>, node_id: u32) -> Result<(), String> {
    let pod_bytes = build_video_format_pod()?;
    let pod = Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| "invalid PipeWire video format pod".to_string())?;
    let mut params = [pod];
    stream
        .connect(
            libspa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("connecting PipeWire video stream: {e}"))
}

/// Builds `PipeWire` stream properties identifying `ferrdp`'s video capture node.
fn video_stream_props() -> pw::properties::PropertiesBox {
    properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "ferrdp",
        *pw::keys::NODE_NAME => "ferrdp-video-capture",
    }
}

/// Runs the dedicated `PipeWire` screencast mainloop until [`VideoControl::Stop`].
#[allow(clippy::too_many_arguments)]
fn run_video_capture_loop(
    pipewire_fd: OwnedFd,
    node_id: u32,
    origin: (u16, u16),
    updates_tx: mpsc::Sender<DisplayUpdate>,
    target_size: Arc<RwLock<DesktopSize>>,
    suppressed: &Arc<AtomicBool>,
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    egfx: Option<EgfxH264Submitter>,
    stop_rx: pw::channel::Receiver<VideoControl>,
    wake_reader: UnixDatagram,
    wake_flags: Arc<AtomicU8>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire video MainLoop: {e}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire video Context: {e}")));
            return;
        }
    };
    let core = match context.connect_fd(pipewire_fd, None) {
        Ok(core) => core,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("connecting PipeWire remote fd: {e}")));
            return;
        }
    };

    let stream =
        match pw::stream::StreamBox::new(&core, "ferrdp-video-capture", video_stream_props()) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("creating PipeWire video Stream: {e}")));
                return;
            }
        };

    let started_at = Instant::now();
    let shared = Rc::new(RefCell::new(SharedCaptureState {
        egfx,
        cached_frame: None,
        pending_egfx_frame: false,
    }));

    let state = VideoListenerState {
        updates_tx: updates_tx.clone(),
        target_size,
        suppressed: Arc::clone(suppressed),
        pointer_mapping,
        shared: Rc::clone(&shared),
        cursor_cache: CursorCache::new(),
        started_at,
        width: 0,
        height: 0,
        pixel_format: PixelFormat::BgrX32,
        scaled_buf: Vec::new(),
        origin,
    };

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, _, old, new| {
            debug!(?old, ?new, "PipeWire video stream state changed");
        })
        .param_changed(handle_param_changed)
        .process(handle_process_buffer)
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("registering PipeWire video listener: {e}")));
            return;
        }
    };

    if let Err(err) = connect_video_stream(&stream, node_id) {
        let _ = ready_tx.send(Err(err));
        return;
    }

    let mainloop_weak = mainloop.downgrade();
    let _ctrl_attached = stop_rx.attach(mainloop.loop_(), move |msg| match msg {
        VideoControl::Stop => {
            debug!("Stopping PipeWire video capture loop");
            if let Some(ml) = mainloop_weak.upgrade() {
                ml.quit();
            }
        }
    });

    let wake_shared = Rc::clone(&shared);
    let wake_suppressed = Arc::clone(suppressed);
    let wake_updates_tx = updates_tx;
    let _wake_source = mainloop
        .loop_()
        .add_io(wake_reader, IoFlags::IN, move |reader| {
            handle_egfx_wake(
                reader,
                &wake_flags,
                &wake_suppressed,
                &wake_shared,
                &wake_updates_tx,
                origin,
                started_at,
            );
        });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();

    if let Some(ref submitter) = shared.borrow().egfx {
        submitter.set_wake_callback(None);
    }
}

/// Centered aspect-preserving content rectangle inside the client desktop viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    /// Left offset in pixels inside the destination desktop.
    pub x: usize,
    /// Top offset in pixels inside the destination desktop.
    pub y: usize,
    /// Active content width in pixels.
    pub width: usize,
    /// Active content height in pixels.
    pub height: usize,
}

/// Computes the largest centered rectangle inside `dst_w x dst_h` that preserves
/// the source `src_w : src_h` aspect ratio (producing black pillarboxes or letterboxes).
pub fn compute_letterbox_rect(
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> ViewportRect {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return ViewportRect {
            x: 0,
            y: 0,
            width: dst_w,
            height: dst_h,
        };
    }

    let src_width = u64::try_from(src_w).unwrap_or(u64::MAX);
    let src_height = u64::try_from(src_h).unwrap_or(u64::MAX);
    let dst_width = u64::try_from(dst_w).unwrap_or(u64::MAX);
    let dst_height = u64::try_from(dst_h).unwrap_or(u64::MAX);

    let lhs = src_width.saturating_mul(dst_height);
    let rhs = dst_width.saturating_mul(src_height);

    let (fit_w, fit_h) = if lhs >= rhs {
        // Source is wider than (or equal to) destination: fit width, top/bottom letterbox.
        let scaled_h = dst_width
            .saturating_mul(src_height)
            .checked_div(src_width)
            .unwrap_or(1)
            .max(1);
        let h = usize::try_from(scaled_h).unwrap_or(dst_h);
        (dst_w, h.min(dst_h))
    } else {
        // Source is taller than destination: fit height, left/right pillarbox.
        let scaled_w = dst_height
            .saturating_mul(src_width)
            .checked_div(src_height)
            .unwrap_or(1)
            .max(1);
        let w = usize::try_from(scaled_w).unwrap_or(dst_w);
        (w.min(dst_w), dst_h)
    };

    ViewportRect {
        x: dst_w.saturating_sub(fit_w) / 2,
        y: dst_h.saturating_sub(fit_h) / 2,
        width: fit_w,
        height: fit_h,
    }
}

/// Scales a 32-bit pixel frame into `dst_w x dst_h` while preserving the source aspect
/// ratio, padding unused edges with opaque black bars (`[0, 0, 0, 255]`).
pub fn scale_rgba_letterbox(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
    dst: &mut Vec<u8>,
) -> ViewportRect {
    let dst_stride = dst_w.saturating_mul(4);
    dst.resize(dst_stride.saturating_mul(dst_h), 0);

    let vp = compute_letterbox_rect(src_w, src_h, dst_w, dst_h);
    let has_bars = vp.x > 0 || vp.y > 0 || vp.width < dst_w || vp.height < dst_h;
    if has_bars || src_w == 0 || src_h == 0 || vp.width == 0 || vp.height == 0 {
        // Fill opaque black bars (B=0, G=0, R=0, A=255) only when letterbox edges exist.
        for px in dst.as_chunks_mut::<4>().0 {
            *px = [0, 0, 0, 255];
        }
    }
    if src_w == 0 || src_h == 0 || vp.width == 0 || vp.height == 0 || dst_stride == 0 {
        return vp;
    }

    let x_map: Vec<usize> = (0..vp.width)
        .map(|wx| {
            wx.saturating_mul(src_w)
                .checked_div(vp.width)
                .unwrap_or(0)
                .saturating_mul(4)
        })
        .collect();

    for (wy, dst_row) in dst
        .chunks_exact_mut(dst_stride)
        .skip(vp.y)
        .take(vp.height)
        .enumerate()
    {
        let src_y = wy.saturating_mul(src_h).checked_div(vp.height).unwrap_or(0);
        let src_row_offset = src_y.saturating_mul(src_stride);
        for (&src_x_off, out_px) in x_map
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut().skip(vp.x))
        {
            let src_offset = src_row_offset.saturating_add(src_x_off);
            if let Some(in_px) = src.get(src_offset..src_offset.saturating_add(4)) {
                out_px.copy_from_slice(in_px);
            }
        }
    }

    vp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_pillarbox_and_letterbox_rects() {
        // 16:10 (1920x1200) inside 16:9 (1920x1080) -> 96px black bars on left/right.
        assert_eq!(
            compute_letterbox_rect(1920, 1200, 1920, 1080),
            ViewportRect {
                x: 96,
                y: 0,
                width: 1728,
                height: 1080,
            }
        );
        // 16:9 (1920x1080) inside 4:3 (1600x1200) -> 150px black bars on top/bottom.
        assert_eq!(
            compute_letterbox_rect(1920, 1080, 1600, 1200),
            ViewportRect {
                x: 0,
                y: 150,
                width: 1600,
                height: 900,
            }
        );
    }

    #[test]
    fn letterboxes_frame_with_opaque_black_bars() {
        // 2x4 tall source (aspect 1:2) inside 4x4 square dst -> centered 2x4 at x=1..3.
        let mut src = vec![0u8; 2 * 4 * 4];
        for px in src.as_chunks_mut::<4>().0 {
            *px = [10, 20, 30, 255];
        }
        let mut dst = Vec::new();
        let vp = scale_rgba_letterbox(&src, 2, 4, 8, 4, 4, &mut dst);
        assert_eq!(
            vp,
            ViewportRect {
                x: 1,
                y: 0,
                width: 2,
                height: 4,
            }
        );
        // Column 0 (left bar) is opaque black.
        assert_eq!(&dst[0..4], &[0, 0, 0, 255]);
        // Column 1 (content) has source pixel.
        assert_eq!(&dst[4..8], &[10, 20, 30, 255]);
        // Column 3 (right bar) is opaque black.
        assert_eq!(&dst[12..16], &[0, 0, 0, 255]);
    }
}
