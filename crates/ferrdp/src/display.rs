// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::thread;

use anyhow::Result;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_server::{DesktopSize, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::config::ResolvedConfig;
use crate::egfx::{EgfxH264Submitter, SharedEgfxState};
use crate::eis::{PointerMappingState, run_eis_client};
use crate::input::SharedInputSender;
use crate::portal::{ActivePortalSession, start_portal_session};
use crate::video::PipeWireVideoCapture;

/// Active capture + EIS session shared across display reactivations and torn down
/// cleanly when the RDP client disconnects.
struct LiveSession {
    portal: Option<ActivePortalSession>,
    video: Option<PipeWireVideoCapture>,
    updates_tx: mpsc::Sender<DisplayUpdate>,
    updates_rx: Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>,
    input_sender: SharedInputSender,
    eis_shutdown: Option<oneshot::Sender<()>>,
    eis_thread: Option<thread::JoinHandle<()>>,
}

impl LiveSession {
    async fn shutdown(mut self) {
        if let Ok(mut guard) = self.input_sender.write() {
            *guard = None;
        }
        if let Some(tx) = self.eis_shutdown.take() {
            let _ = tx.send(());
        }
        let eis_thread = self.eis_thread.take();
        let video = self.video.take();
        let _ = tokio::task::spawn_blocking(move || {
            drop(video);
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
        drop(self.video.take());
        if let Some(handle) = self.eis_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Handle used by `server::run_server` to tear down the active portal + PipeWire + EIS
/// session asynchronously when a client disconnects.
#[derive(Clone)]
pub struct SessionResetHandle {
    live_session: Arc<std::sync::Mutex<Option<LiveSession>>>,
}

impl SessionResetHandle {
    pub async fn reset(&self) {
        let old = self.live_session.lock().ok().and_then(|mut g| g.take());
        if let Some(session) = old {
            debug!("Tearing down active portal + PipeWire + EIS session on disconnect");
            session.shutdown().await;
        }
    }
}

pub struct ChannelDisplayUpdates {
    rx: Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for ChannelDisplayUpdates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        let mut rx = self.rx.lock().await;
        Ok(rx.recv().await)
    }
}

/// Bridges `ironrdp_server::RdpServerDisplay` to an XDG Portal + PipeWire + EIS session.
pub struct PortalDisplayHandler {
    config: ResolvedConfig,
    suppressed: Arc<AtomicBool>,
    egfx: Option<SharedEgfxState>,
    pointer_mapping: Arc<RwLock<PointerMappingState>>,
    input_sender: SharedInputSender,
    target_size: Arc<RwLock<DesktopSize>>,
    live_session: Arc<std::sync::Mutex<Option<LiveSession>>>,
}

impl PortalDisplayHandler {
    pub fn new(
        config: ResolvedConfig,
        suppressed: Arc<AtomicBool>,
        egfx: Option<SharedEgfxState>,
        input_sender: SharedInputSender,
    ) -> (Self, SessionResetHandle) {
        let initial_size = config
            .virtual_monitor
            .as_ref()
            .map(|vm| DesktopSize {
                width: vm.width,
                height: vm.height,
            })
            .unwrap_or(DesktopSize {
                width: 1920,
                height: 1080,
            });

        let live_session = Arc::new(std::sync::Mutex::new(None));
        let reset_handle = SessionResetHandle {
            live_session: Arc::clone(&live_session),
        };

        let handler = Self {
            config,
            suppressed,
            egfx,
            pointer_mapping: Arc::new(RwLock::new(PointerMappingState::default())),
            input_sender,
            target_size: Arc::new(RwLock::new(initial_size)),
            live_session,
        };

        (handler, reset_handle)
    }

    async fn ensure_session_rx(&self) -> Result<Arc<Mutex<mpsc::Receiver<DisplayUpdate>>>> {
        if let Ok(guard) = self.live_session.lock()
            && let Some(existing) = guard.as_ref()
        {
            return Ok(Arc::clone(&existing.updates_rx));
        }

        let mut portal = start_portal_session(&self.config).await?;
        let target = self.target_size.read().map(|s| *s).unwrap_or(DesktopSize {
            width: portal.initial_width,
            height: portal.initial_height,
        });

        if let Ok(mut map) = self.pointer_mapping.write() {
            map.stream_width = u32::from(target.width);
            map.stream_height = u32::from(target.height);
            map.mapping_id = portal.mapping_id.clone();
        }

        let (eis_shutdown, eis_thread) = if let Some(eis_fd) = portal.eis_fd.take() {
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
        } else {
            (None, None)
        };

        let (tx, rx) = mpsc::channel(8);
        let pipewire_fd = portal.pipewire_fd.try_clone()?;
        let egfx_submitter = self
            .egfx
            .as_ref()
            .map(|state| EgfxH264Submitter::new(state.clone(), self.config.quality));
        let video = PipeWireVideoCapture::start(
            pipewire_fd,
            portal.node_id,
            tx.clone(),
            Arc::clone(&self.target_size),
            Arc::clone(&self.suppressed),
            Arc::clone(&self.pointer_mapping),
            egfx_submitter,
        )?;

        let updates_rx = Arc::new(Mutex::new(rx));
        let session = LiveSession {
            portal: Some(portal),
            video: Some(video),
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
        self.target_size.read().map(|s| *s).unwrap_or(DesktopSize {
            width: 1920,
            height: 1080,
        })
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

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        let rx = self.ensure_session_rx().await?;
        Ok(Box::new(ChannelDisplayUpdates { rx }))
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        if let Some(monitor) = layout.monitors().first() {
            let (raw_w, raw_h) = monitor.dimensions();
            let width = u16::try_from(raw_w).unwrap_or(1920);
            let height = u16::try_from(raw_h).unwrap_or(1080);
            if width < 200 || height < 200 {
                return;
            }
            let new_size = DesktopSize { width, height };
            let changed = self
                .target_size
                .write()
                .map(|mut cur| {
                    let diff = *cur != new_size;
                    *cur = new_size;
                    diff
                })
                .unwrap_or(false);
            if !changed {
                return;
            }
            if let Ok(mut map) = self.pointer_mapping.write() {
                map.stream_width = u32::from(width);
                map.stream_height = u32::from(height);
            }
            info!(width, height, "Applying client monitor layout resize");
            if let Ok(guard) = self.live_session.lock()
                && let Some(session) = guard.as_ref()
            {
                let _ = session.updates_tx.try_send(DisplayUpdate::Resize(new_size));
            }
        }
    }
}
