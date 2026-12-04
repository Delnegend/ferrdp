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
use crate::egfx::{EgfxH264Submitter, EgfxWakeEvent, SubmitOutcome};
use crate::eis::PointerMappingState;

static PW_VIDEO_INIT: Once = Once::new();

const WAKE_READY: u8 = 1 << 0;
const WAKE_ACK: u8 = 1 << 1;

enum VideoControl {
    Stop,
}

/// Captures raw RGBA/BGRA frames from a PipeWire screencast node on a dedicated
/// thread and pushes `DisplayUpdate`s into `ironrdp-server`.
pub struct PipeWireVideoCapture {
    stop_tx: pw::channel::Sender<VideoControl>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireVideoCapture {
    pub fn start(
        pipewire_fd: OwnedFd,
        node_id: u32,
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
            .name("ferrdp_video_pw".to_string())
            .spawn(move || {
                run_video_capture_loop(
                    pipewire_fd,
                    node_id,
                    updates_tx,
                    target_size,
                    suppressed,
                    pointer_mapping,
                    egfx,
                    control_rx,
                    wake_reader,
                    wake_flags,
                    ready_tx,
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

struct CachedFrame {
    width: u16,
    height: u16,
    pixel_format: PixelFormat,
    stride: usize,
    data: Vec<u8>,
}

struct SharedCaptureState {
    egfx: Option<EgfxH264Submitter>,
    last_frame: Option<CachedFrame>,
    pending_egfx_frame: bool,
}

struct VideoListenerState {
    updates_tx: mpsc::Sender<DisplayUpdate>,
    target_size: Arc<RwLock<DesktopSize>>,
    suppressed: Arc<AtomicBool>,
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    shared: Rc<RefCell<SharedCaptureState>>,
    cursor_cache: CursorCache,
    started_at: Instant,
    width: u16,
    height: u16,
    pixel_format: PixelFormat,
    scaled_buf: Vec<u8>,
}

fn send_bitmap_update(
    updates_tx: &mpsc::Sender<DisplayUpdate>,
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
        x: 0,
        y: 0,
        width: w,
        height: h,
        format: pixel_format,
        data: Bytes::copy_from_slice(pixels),
        stride: nz_stride,
    });
    let _ = updates_tx.try_send(update);
}

fn spa_video_to_pixel_format(fmt: VideoFormat) -> Option<PixelFormat> {
    match fmt {
        VideoFormat::BGRx => Some(PixelFormat::BgrX32),
        VideoFormat::BGRA => Some(PixelFormat::BgrA32),
        VideoFormat::RGBx => Some(PixelFormat::RgbX32),
        VideoFormat::RGBA => Some(PixelFormat::RgbA32),
        _ => None,
    }
}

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

#[allow(clippy::too_many_arguments)]
fn run_video_capture_loop(
    pipewire_fd: OwnedFd,
    node_id: u32,
    updates_tx: mpsc::Sender<DisplayUpdate>,
    target_size: Arc<RwLock<DesktopSize>>,
    suppressed: Arc<AtomicBool>,
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    egfx: Option<EgfxH264Submitter>,
    stop_rx: pw::channel::Receiver<VideoControl>,
    wake_reader: UnixDatagram,
    wake_flags: Arc<AtomicU8>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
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

    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "ferrdp",
        *pw::keys::NODE_NAME => "ferrdp-video-capture",
    };

    let stream = match pw::stream::StreamBox::new(&core, "ferrdp-video-capture", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire video Stream: {e}")));
            return;
        }
    };

    let started_at = Instant::now();
    let shared = Rc::new(RefCell::new(SharedCaptureState {
        egfx,
        last_frame: None,
        pending_egfx_frame: false,
    }));

    let state = VideoListenerState {
        updates_tx: updates_tx.clone(),
        target_size,
        suppressed: Arc::clone(&suppressed),
        pointer_mapping,
        shared: Rc::clone(&shared),
        cursor_cache: CursorCache::new(),
        started_at,
        width: 0,
        height: 0,
        pixel_format: PixelFormat::BgrX32,
        scaled_buf: Vec::new(),
    };

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, _, old, new| {
            debug!(?old, ?new, "PipeWire video stream state changed");
        })
        .param_changed(|stream, state, id, param| {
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

            if let Ok(meta_bytes) = pw_cursor::build_cursor_meta_param()
                && let Some(meta_pod) = Pod::from_bytes(&meta_bytes)
            {
                let mut meta_params = [meta_pod];
                if let Err(err) = stream.update_params(&mut meta_params) {
                    warn!(error = %err, "Failed requesting SPA_META_Cursor metadata on PipeWire stream");
                }
            }

            let desktop = state
                .target_size
                .read()
                .map(|s| *s)
                .unwrap_or(DesktopSize { width, height });
            let vp = compute_letterbox_rect(
                usize::from(width),
                usize::from(height),
                usize::from(desktop.width),
                usize::from(desktop.height),
            );
            if let Ok(mut map) = state.pointer_mapping.write() {
                map.stream_width = u32::from(desktop.width);
                map.stream_height = u32::from(desktop.height);
                map.viewport_x = vp.x as u32;
                map.viewport_y = vp.y as u32;
                map.viewport_width = vp.width as u32;
                map.viewport_height = vp.height as u32;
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
        })
        .process(|stream, state| {
            pw_cursor::with_dequeued_buffer(stream, |video_data, cursor_update| {
                if let Some(cursor_upd) = cursor_update {
                    for display_upd in state.cursor_cache.process(cursor_upd) {
                        let _ = state.updates_tx.try_send(display_upd);
                    }
                }

                if state.suppressed.load(Ordering::Relaxed)
                    || state.width == 0
                    || state.height == 0
                {
                    return;
                }

                let Some(video) = video_data else {
                    return;
                };
                let stride = if video.stride > 0 {
                    video.stride
                } else {
                    usize::from(state.width) * 4
                };
                let required = stride.saturating_mul(usize::from(state.height));
                if video.bytes.len() < required {
                    return;
                }

                let target = state.target_size.read().map(|s| *s).unwrap_or(DesktopSize {
                    width: state.width,
                    height: state.height,
                });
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

                let Some(width) = NonZeroU16::new(dst_w) else {
                    return;
                };
                let Some(height) = NonZeroU16::new(dst_h) else {
                    return;
                };

                let src_slice = &video.bytes[..required];
                let (out_slice, out_stride): (&[u8], usize) =
                    if dst_w == state.width && dst_h == state.height {
                        if let Ok(mut map) = state.pointer_mapping.write()
                            && (map.viewport_width != u32::from(dst_w)
                                || map.viewport_height != u32::from(dst_h)
                                || map.viewport_x != 0
                                || map.viewport_y != 0)
                        {
                            map.stream_width = u32::from(dst_w);
                            map.stream_height = u32::from(dst_h);
                            map.viewport_x = 0;
                            map.viewport_y = 0;
                            map.viewport_width = u32::from(dst_w);
                            map.viewport_height = u32::from(dst_h);
                        }
                        (src_slice, stride)
                    } else {
                        let vp = scale_rgba_letterbox(
                            src_slice,
                            usize::from(state.width),
                            usize::from(state.height),
                            stride,
                            usize::from(dst_w),
                            usize::from(dst_h),
                            &mut state.scaled_buf,
                        );
                        if let Ok(mut map) = state.pointer_mapping.write()
                            && (map.viewport_x != vp.x as u32
                                || map.viewport_y != vp.y as u32
                                || map.viewport_width != vp.width as u32
                                || map.viewport_height != vp.height as u32)
                        {
                            map.stream_width = u32::from(dst_w);
                            map.stream_height = u32::from(dst_h);
                            map.viewport_x = vp.x as u32;
                            map.viewport_y = vp.y as u32;
                            map.viewport_width = vp.width as u32;
                            map.viewport_height = vp.height as u32;
                        }
                        (&state.scaled_buf, usize::from(dst_w) * 4)
                    };

                let Some(nz_stride) = NonZeroUsize::new(out_stride) else {
                    return;
                };

                let mut shared = state.shared.borrow_mut();
                shared.last_frame = Some(CachedFrame {
                    width: dst_w,
                    height: dst_h,
                    pixel_format: state.pixel_format,
                    stride: out_stride,
                    data: out_slice.to_vec(),
                });

                let ts_ms = (state.started_at.elapsed().as_millis() & 0xFFFF_FFFF) as u32;
                if let Some(egfx) = shared.egfx.as_mut() {
                    match egfx.submit_frame(
                        dst_w,
                        dst_h,
                        state.pixel_format,
                        out_slice,
                        out_stride,
                        ts_ms,
                    ) {
                        SubmitOutcome::Sent => {
                            shared.pending_egfx_frame = false;
                            return;
                        }
                        SubmitOutcome::Deferred => {
                            shared.pending_egfx_frame = true;
                            return;
                        }
                        SubmitOutcome::FallbackToBitmap => {
                            shared.pending_egfx_frame = false;
                        }
                    }
                }
                drop(shared);

                send_bitmap_update(
                    &state.updates_tx,
                    width.get(),
                    height.get(),
                    state.pixel_format,
                    nz_stride.get(),
                    out_slice,
                );
            });
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("registering PipeWire video listener: {e}")));
            return;
        }
    };

    let pod_bytes = match build_video_format_pod() {
        Ok(b) => b,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        let _ = ready_tx.send(Err("invalid PipeWire video format pod".to_string()));
        return;
    };

    let mut params = [pod];
    if let Err(e) = stream.connect(
        libspa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("connecting PipeWire video stream: {e}")));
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
    let wake_suppressed = Arc::clone(&suppressed);
    let wake_updates_tx = updates_tx;
    let _wake_source = mainloop
        .loop_()
        .add_io(wake_reader, IoFlags::IN, move |reader| {
            let mut buf = [0u8; 64];
            while reader.recv(&mut buf).is_ok() {}
            let flags = wake_flags.swap(0, Ordering::AcqRel);
            if flags == 0 || wake_suppressed.load(Ordering::Relaxed) {
                return;
            }
            let mut state = wake_shared.borrow_mut();
            let should_flush =
                (flags & WAKE_READY) != 0 || ((flags & WAKE_ACK) != 0 && state.pending_egfx_frame);
            if !should_flush {
                return;
            }
            let Some(frame) = state.last_frame.as_ref() else {
                return;
            };
            let width = frame.width;
            let height = frame.height;
            let pixel_format = frame.pixel_format;
            let stride = frame.stride;
            let data = frame.data.clone();
            let ts_ms = (started_at.elapsed().as_millis() & 0xFFFF_FFFF) as u32;

            let outcome = state
                .egfx
                .as_mut()
                .map(|egfx| egfx.submit_frame(width, height, pixel_format, &data, stride, ts_ms));
            match outcome {
                Some(SubmitOutcome::Sent) => {
                    state.pending_egfx_frame = false;
                }
                Some(SubmitOutcome::Deferred) => {
                    state.pending_egfx_frame = true;
                }
                Some(SubmitOutcome::FallbackToBitmap) => {
                    state.pending_egfx_frame = false;
                    drop(state);
                    send_bitmap_update(
                        &wake_updates_tx,
                        width,
                        height,
                        pixel_format,
                        stride,
                        &data,
                    );
                }
                None => {}
            }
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
    pub x: usize,
    pub y: usize,
    pub width: usize,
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

    let lhs = (src_w as u64).saturating_mul(dst_h as u64);
    let rhs = (dst_w as u64).saturating_mul(src_h as u64);

    let (fit_w, fit_h) = if lhs >= rhs {
        // Source is wider than (or equal to) destination: fit width, top/bottom letterbox.
        let h = (((dst_w as u64).saturating_mul(src_h as u64)) / (src_w as u64)).max(1) as usize;
        (dst_w, h.min(dst_h))
    } else {
        // Source is taller than destination: fit height, left/right pillarbox.
        let w = (((dst_h as u64).saturating_mul(src_w as u64)) / (src_h as u64)).max(1) as usize;
        (w.min(dst_w), dst_h)
    };

    ViewportRect {
        x: (dst_w - fit_w) / 2,
        y: (dst_h - fit_h) / 2,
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
    let dst_stride = dst_w * 4;
    dst.resize(dst_stride * dst_h, 0);
    // Fill opaque black bars (B=0, G=0, R=0, A=255).
    for px in dst.as_chunks_mut::<4>().0 {
        *px = [0, 0, 0, 255];
    }

    let vp = compute_letterbox_rect(src_w, src_h, dst_w, dst_h);
    if src_w == 0 || src_h == 0 || vp.width == 0 || vp.height == 0 {
        return vp;
    }

    for wy in 0..vp.height {
        let src_y = (wy * src_h) / vp.height;
        let src_row_offset = src_y * src_stride;
        let dst_y = vp.y + wy;
        let dst_row = &mut dst[dst_y * dst_stride..(dst_y + 1) * dst_stride];
        for wx in 0..vp.width {
            let src_x = (wx * src_w) / vp.width;
            let src_px = src_row_offset + src_x * 4;
            let dst_px = (vp.x + wx) * 4;
            if src_px + 4 <= src.len() {
                dst_row[dst_px..dst_px + 4].copy_from_slice(&src[src_px..src_px + 4]);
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
