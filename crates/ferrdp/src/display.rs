// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::thread;

use anyhow::Result;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_server::{
    DesktopSize, DisplayContext, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerError, ServerErrorExt as _, ServerResult,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::config::ResolvedConfig;
use crate::display_layout::{DynamicDisplayController, ParsedMonitorLayout, parse_monitor_layout};
use crate::egfx::{EgfxH264Submitter, SharedEgfxState};
use crate::eis::{MonitorPointerRegion, PointerMappingState, run_eis_client};
use crate::input::SharedInputSender;
use crate::portal::{ActivePortalSession, normalize_portal_streams, start_portal_session};
use crate::video::PipeWireVideoCapture;

/// Active capture + EIS session shared across display reactivations and torn down
/// cleanly when the RDP client disconnects.
struct LiveSession {
    /// Active XDG `RemoteDesktop` + `ScreenCast` portal session.
    portal: Option<ActivePortalSession>,
    /// Running `PipeWire` video capture thread handles (one per streamed monitor).
    videos: Vec<PipeWireVideoCapture>,
    /// Display update sender shared with layout resize notifications.
    updates_tx: mpsc::Sender<DisplayUpdate>,
    /// Display update receiver drained by `ironrdp-server`.
    updates_rx: Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>,
    /// Shared input sender swapped to `None` on teardown.
    input_sender: SharedInputSender,
    /// Oneshot trigger stopping the EIS worker thread.
    eis_shutdown: Option<oneshot::Sender<()>>,
    /// Join handle for the dedicated EIS worker thread.
    eis_thread: Option<thread::JoinHandle<()>>,
}

impl LiveSession {
    /// Stops `PipeWire` capture and EIS off the async thread, then closes the portal session.
    async fn shutdown(mut self) {
        if let Ok(mut guard) = self.input_sender.write() {
            *guard = None;
        }
        if let Some(tx) = self.eis_shutdown.take() {
            let _ = tx.send(());
        }
        let eis_thread = self.eis_thread.take();
        let videos = std::mem::take(&mut self.videos);
        let _ = tokio::task::spawn_blocking(move || {
            drop(videos);
            if let Some(handle) = eis_thread {
                let _ = handle.join();
            }
        })
        .await;
        if let Some(portal) = self.portal.take() {
            portal.close().await;
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.input_sender.write() {
            *guard = None;
        }
        if let Some(tx) = self.eis_shutdown.take() {
            let _ = tx.send(());
        }
        self.videos.clear();
        if let Some(handle) = self.eis_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Handle used by `server::run_server` to tear down the active portal + `PipeWire` + EIS
/// session asynchronously when a client disconnects.
#[derive(Clone)]
pub struct SessionResetHandle {
    /// Shared slot owning the connection's live portal, video, and EIS session.
    live_session: Arc<std::sync::Mutex<Option<LiveSession>>>,
    /// Watch sender cancelling any in-flight XDG portal approval prompt for this connection.
    portal_cancel: watch::Sender<bool>,
    /// Controller restoring any live Wayland output mode/scale adjustments on disconnect.
    dynamic_display: Arc<std::sync::Mutex<DynamicDisplayController>>,
}

impl SessionResetHandle {
    /// Signals any in-flight portal prompt to cancel and close its D-Bus session.
    pub fn cancel_pending_portal(&self) {
        let _ = self.portal_cancel.send(true);
    }

    /// Tears down any live portal, `PipeWire`, and EIS resources held by this connection.
    pub async fn reset(&self) {
        self.cancel_pending_portal();
        let old = self.live_session.lock().ok().and_then(|mut g| g.take());
        if let Some(session) = old {
            debug!("Tearing down active portal + PipeWire + EIS session on disconnect");
            session.shutdown().await;
        }
        let controller = Arc::clone(&self.dynamic_display);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut ctrl) = controller.lock() {
                ctrl.restore();
            }
        })
        .await;
    }
}

/// Async stream adapter yielding `DisplayUpdate` items from an `mpsc::Receiver`.
pub struct ChannelDisplayUpdates {
    /// Shared display update receiver.
    rx: Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for ChannelDisplayUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        let mut rx = self.rx.lock().await;
        Ok(rx.recv().await)
    }
}

/// Bridges `ironrdp_server::RdpServerDisplay` to an XDG Portal + `PipeWire` + EIS session.
pub struct PortalDisplayHandler {
    /// Resolved server configuration.
    config: ResolvedConfig,
    /// Shared client output-suppression flag managed by `ironrdp-server`.
    suppressed: Arc<AtomicBool>,
    /// Shared EGFX H.264 pipeline state when H.264 is enabled.
    egfx: Option<SharedEgfxState>,
    /// Shared coordinate mapping between the RDP viewport and Wayland EIS regions.
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    /// Shared input sender linking `RdpInputBridge` to the active EIS loop.
    input_sender: SharedInputSender,
    /// Negotiated target desktop dimensions for capture scaling.
    target_size: Arc<RwLock<DesktopSize>>,
    /// Active portal, `PipeWire`, and EIS session for this connection.
    live_session: Arc<std::sync::Mutex<Option<LiveSession>>>,
    /// Cancellation watch receiver aborting any pending portal approval prompt.
    portal_cancel: watch::Receiver<bool>,
    /// Most recent `MS-RDPEDISP` monitor layout received from the client.
    client_layout: Arc<RwLock<Option<ParsedMonitorLayout>>>,
    /// Optional dynamic Wayland display mode/HiDPI scale controller with disconnect restore.
    dynamic_display: Arc<std::sync::Mutex<DynamicDisplayController>>,
}

impl PortalDisplayHandler {
    /// Creates a new [`PortalDisplayHandler`] paired with a [`SessionResetHandle`].
    pub fn new(
        config: ResolvedConfig,
        egfx: Option<SharedEgfxState>,
        input_sender: SharedInputSender,
    ) -> (Self, SessionResetHandle) {
        let initial_size = config.virtual_monitor.as_ref().map_or(
            DesktopSize {
                width: 1920,
                height: 1080,
            },
            |vm| DesktopSize {
                width: vm.width,
                height: vm.height,
            },
        );

        let live_session = Arc::new(std::sync::Mutex::new(None));
        let (portal_cancel_tx, portal_cancel_rx) = watch::channel(false);
        let dynamic_display = Arc::new(std::sync::Mutex::new(DynamicDisplayController::default()));
        let reset_handle = SessionResetHandle {
            live_session: Arc::clone(&live_session),
            portal_cancel: portal_cancel_tx,
            dynamic_display: Arc::clone(&dynamic_display),
        };

        let handler = Self {
            config,
            suppressed: Arc::new(AtomicBool::new(false)),
            egfx,
            pointer_mapping: Arc::new(RwLock::new(PointerMappingState::default())),
            input_sender,
            target_size: Arc::new(RwLock::new(initial_size)),
            live_session,
            portal_cancel: portal_cancel_rx,
            client_layout: Arc::new(RwLock::new(None)),
            dynamic_display,
        };

        (handler, reset_handle)
    }

    /// Applies the negotiated layout to KDE Wayland when `dynamic_display` is enabled.
    async fn apply_initial_dynamic_display(&self, target: DesktopSize) {
        if !self.config.dynamic_display {
            return;
        }
        let layout = self.client_layout.read().ok().and_then(|g| g.clone());
        let controller = Arc::clone(&self.dynamic_display);
        let monitor_index = self.config.monitor_index;
        let scale = layout.as_ref().and_then(|l| l.scale_percent);
        let orientation = layout.as_ref().and_then(|l| l.orientation);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut ctrl) = controller.lock() {
                ctrl.apply(
                    target.width,
                    target.height,
                    scale,
                    orientation,
                    monitor_index,
                );
            }
        })
        .await;
    }

    /// Starts one or more `PipeWire` video capture streams matching the portal's selected outputs.
    fn start_video_streams(
        &self,
        portal: &ActivePortalSession,
        tx: &mpsc::Sender<DisplayUpdate>,
    ) -> Result<Vec<PipeWireVideoCapture>> {
        if portal.streams.len() <= 1 {
            let pipewire_fd = portal.pipewire_fd.try_clone()?;
            let egfx_submitter = self.egfx.as_ref().map(|state| {
                EgfxH264Submitter::new(
                    state.clone(),
                    self.config.quality,
                    self.config.adaptive_quality,
                )
            });
            let video = PipeWireVideoCapture::start(
                pipewire_fd,
                portal.node_id,
                tx.clone(),
                Arc::clone(&self.target_size),
                Arc::clone(&self.suppressed),
                Arc::clone(&self.pointer_mapping),
                egfx_submitter,
            )?;
            return Ok(vec![video]);
        }

        let (combined_size, normalized, gfx_monitors) = normalize_portal_streams(&portal.streams);
        info!(
            monitors = normalized.len(),
            width = combined_size.width,
            height = combined_size.height,
            "Starting multi-monitor PipeWire capture and EGFX surfaces"
        );
        if let Some(ref egfx) = self.egfx {
            egfx.set_virtual_desktop(combined_size.width, combined_size.height, gfx_monitors);
        }
        let pointer_regions: Vec<MonitorPointerRegion> = normalized
            .iter()
            .map(|n| MonitorPointerRegion {
                x: n.origin_x,
                y: n.origin_y,
                width: u32::from(n.stream.width),
                height: u32::from(n.stream.height),
                mapping_id: n.stream.mapping_id.clone(),
            })
            .collect();
        if let Ok(mut map) = self.pointer_mapping.write() {
            map.stream_width = u32::from(combined_size.width);
            map.stream_height = u32::from(combined_size.height);
            map.monitors = pointer_regions;
        }
        let size_changed = self.target_size.write().is_ok_and(|mut cur| {
            let diff = *cur != combined_size;
            *cur = combined_size;
            diff
        });
        if size_changed {
            let _ = tx.try_send(DisplayUpdate::Resize(combined_size));
        }

        let mut captures = Vec::with_capacity(normalized.len());
        for (slot, entry) in normalized.iter().enumerate() {
            let pipewire_fd = portal.pipewire_fd.try_clone()?;
            let per_monitor_size = Arc::new(RwLock::new(DesktopSize {
                width: entry.stream.width,
                height: entry.stream.height,
            }));
            let egfx_submitter = self.egfx.as_ref().map(|state| {
                EgfxH264Submitter::new_for_monitor(
                    state.clone(),
                    slot,
                    (entry.origin_x, entry.origin_y),
                    self.config.quality,
                    self.config.adaptive_quality,
                )
            });
            let origin_u16 = (
                u16::try_from(entry.origin_x).unwrap_or(0),
                u16::try_from(entry.origin_y).unwrap_or(0),
            );
            let video = PipeWireVideoCapture::start_on_output(
                pipewire_fd,
                entry.stream.node_id,
                origin_u16,
                tx.clone(),
                per_monitor_size,
                Arc::clone(&self.suppressed),
                Arc::clone(&self.pointer_mapping),
                egfx_submitter,
            )?;
            captures.push(video);
        }
        Ok(captures)
    }

    /// Starts the portal, EIS, and `PipeWire` capture session once per connection and returns its update receiver.
    async fn ensure_session_rx(&self) -> Result<Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>> {
        if let Ok(guard) = self.live_session.lock()
            && let Some(existing) = guard.as_ref()
        {
            return Ok(Arc::clone(&existing.updates_rx));
        }

        let mut portal = start_portal_session(&self.config, self.portal_cancel.clone()).await?;
        let target = self.target_size.read().map_or(
            DesktopSize {
                width: portal.initial_width,
                height: portal.initial_height,
            },
            |s| *s,
        );

        self.apply_initial_dynamic_display(target).await;

        if let Ok(mut map) = self.pointer_mapping.write() {
            map.stream_width = u32::from(target.width);
            map.stream_height = u32::from(target.height);
            map.mapping_id.clone_from(&portal.mapping_id);
        }

        let (eis_shutdown, eis_thread) = portal.eis_fd.take().map_or((None, None), |eis_fd| {
            let (in_tx, in_rx) = mpsc::unbounded_channel();
            if let Ok(mut guard) = self.input_sender.write() {
                *guard = Some(in_tx);
            }
            let mapping = Arc::clone(&self.pointer_mapping);
            let (stop_tx, stop_rx) = oneshot::channel();
            let handle = thread::Builder::new()
                .name("ferrdp_eis".to_string())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        warn!("Failed creating current-thread runtime for EIS");
                        return;
                    };
                    let local = tokio::task::LocalSet::new();
                    local.block_on(&rt, async move {
                        tokio::select! {
                            res = run_eis_client(eis_fd, in_rx, mapping) => {
                                if let Err(err) = res {
                                    warn!(error = %err, "EIS input loop ended with error");
                                }
                            }
                            _ = stop_rx => {
                                debug!("Stopping EIS input loop");
                            }
                        }
                    });
                })
                .ok();
            (Some(stop_tx), handle)
        });

        let (tx, rx) = mpsc::channel(16);
        let videos = self.start_video_streams(&portal, &tx)?;

        let updates_rx = Arc::new(Mutex::new(rx));
        let session = LiveSession {
            portal: Some(portal),
            videos,
            updates_tx: tx,
            updates_rx: Arc::clone(&updates_rx),
            input_sender: Arc::clone(&self.input_sender),
            eis_shutdown,
            eis_thread,
        };

        if let Ok(mut guard) = self.live_session.lock() {
            *guard = Some(session);
        }

        Ok(updates_rx)
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for PortalDisplayHandler {
    async fn size(&mut self) -> DesktopSize {
        self.target_size.read().map_or(
            DesktopSize {
                width: 1920,
                height: 1080,
            },
            |s| *s,
        )
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        if client_size.width >= 200 && client_size.height >= 200 {
            info!(
                width = client_size.width,
                height = client_size.height,
                "Adopted client negotiated desktop size"
            );
            if let Ok(mut target) = self.target_size.write() {
                *target = client_size;
            }
            if let Ok(mut map) = self.pointer_mapping.write() {
                map.stream_width = u32::from(client_size.width);
                map.stream_height = u32::from(client_size.height);
            }
            return client_size;
        }
        self.size().await
    }

    async fn updates(
        &mut self,
        ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.suppressed = ctx.display_suppressed;
        let rx = self
            .ensure_session_rx()
            .await
            .map_err(|err| ServerError::reason("portal display session", format!("{err:#}")))?;
        Ok(Box::new(ChannelDisplayUpdates { rx }))
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        let Some(parsed) = parse_monitor_layout(&layout) else {
            return;
        };
        let new_size = parsed.desktop_size;
        let size_changed = self.target_size.write().is_ok_and(|mut cur| {
            let diff = *cur != new_size;
            *cur = new_size;
            diff
        });
        let layout_changed = self.client_layout.write().is_ok_and(|mut cur| {
            let diff = cur.as_ref() != Some(&parsed);
            *cur = Some(parsed.clone());
            diff
        });
        if !size_changed && !layout_changed {
            return;
        }

        if let Some(ref egfx) = self.egfx {
            egfx.set_monitors(parsed.gfx_monitors.clone());
        }

        if size_changed && let Ok(mut map) = self.pointer_mapping.write() {
            map.stream_width = u32::from(new_size.width);
            map.stream_height = u32::from(new_size.height);
            // Reset stale letterbox bounds until the next captured frame recomputes them.
            map.viewport_x = 0;
            map.viewport_y = 0;
            map.viewport_width = u32::from(new_size.width);
            map.viewport_height = u32::from(new_size.height);
        }

        info!(
            width = new_size.width,
            height = new_size.height,
            monitors = parsed.gfx_monitors.len(),
            scale_percent = ?parsed.scale_percent,
            orientation = ?parsed.orientation,
            dynamic_display = self.config.dynamic_display,
            "Applying client monitor layout update"
        );

        if self.config.dynamic_display {
            let controller = Arc::clone(&self.dynamic_display);
            let monitor_index = self.config.monitor_index;
            let scale = parsed.scale_percent;
            let orientation = parsed.orientation;
            if let Ok(mut ctrl) = controller.lock() {
                ctrl.apply(
                    new_size.width,
                    new_size.height,
                    scale,
                    orientation,
                    monitor_index,
                );
            }
        }

        if size_changed
            && let Ok(guard) = self.live_session.lock()
            && let Some(session) = guard.as_ref()
        {
            let _ = session.updates_tx.try_send(DisplayUpdate::Resize(new_size));
        }
    }
}
