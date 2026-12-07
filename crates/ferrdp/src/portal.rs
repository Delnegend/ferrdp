// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::os::fd::OwnedFd;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::DesktopSize;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::cli::OperationMode;
use crate::config::{ResolvedConfig, load_restore_token, save_restore_token};

/// Maximum duration to wait for interactive XDG Desktop Portal approval before
/// closing the portal session so abandoned prompts do not stack up on the desktop.
const PORTAL_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Metadata describing one `PipeWire` video stream returned by the XDG `ScreenCast` portal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalStreamInfo {
    /// `PipeWire` stream node identifier for video capture.
    pub node_id: u32,
    /// Compositor logical X origin reported by the portal (`0` if omitted).
    pub x: i32,
    /// Compositor logical Y origin reported by the portal (`0` if omitted).
    pub y: i32,
    /// Initial reported video stream width in pixels.
    pub width: u16,
    /// Initial reported video stream height in pixels.
    pub height: u16,
    /// Optional compositor output mapping ID used to match EIS pointer/touch regions.
    pub mapping_id: Option<String>,
}

/// One portal video stream with coordinates normalized to a `(0, 0)` virtual desktop origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedPortalStream {
    /// Original portal stream metadata.
    pub stream: PortalStreamInfo,
    /// Non-negative X origin inside the normalized RDP virtual desktop.
    pub origin_x: u32,
    /// Non-negative Y origin inside the normalized RDP virtual desktop.
    pub origin_y: u32,
}

/// Normalizes one or more portal streams into a `(0, 0)`-based virtual desktop bounding box
/// and `MS-RDPEGFX` `ResetGraphics` monitor rectangles.
pub fn normalize_portal_streams(
    streams: &[PortalStreamInfo],
) -> (DesktopSize, Vec<NormalizedPortalStream>, Vec<Monitor>) {
    if streams.is_empty() {
        let size = DesktopSize {
            width: 1920,
            height: 1080,
        };
        return (size, Vec::new(), Vec::new());
    }

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;

    for s in streams {
        let x0 = i64::from(s.x);
        let y0 = i64::from(s.y);
        let x1 = x0.saturating_add(i64::from(s.width));
        let y1 = y0.saturating_add(i64::from(s.height));
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }

    let total_width = u32::try_from(max_x.saturating_sub(min_x))
        .unwrap_or(8192)
        .clamp(200, 8192)
        & !1;
    let total_height = u32::try_from(max_y.saturating_sub(min_y))
        .unwrap_or(8192)
        .clamp(200, 8192);
    let desktop_size = DesktopSize {
        width: u16::try_from(total_width).unwrap_or(1920),
        height: u16::try_from(total_height).unwrap_or(1080),
    };

    let primary_idx = streams
        .iter()
        .position(|s| s.x == 0 && s.y == 0)
        .unwrap_or(0);

    let mut normalized = Vec::with_capacity(streams.len());
    let mut gfx_monitors = Vec::with_capacity(streams.len());
    for (idx, s) in streams.iter().enumerate() {
        let ox = u32::try_from(i64::from(s.x).saturating_sub(min_x)).unwrap_or(0);
        let oy = u32::try_from(i64::from(s.y).saturating_sub(min_y)).unwrap_or(0);
        let left = i32::try_from(ox).unwrap_or(0);
        let top = i32::try_from(oy).unwrap_or(0);
        let right = left
            .saturating_add(i32::from(s.width))
            .saturating_sub(1)
            .max(left);
        let bottom = top
            .saturating_add(i32::from(s.height))
            .saturating_sub(1)
            .max(top);
        let flags = if idx == primary_idx {
            MonitorFlags::PRIMARY
        } else {
            MonitorFlags::empty()
        };
        gfx_monitors.push(Monitor {
            left,
            top,
            right,
            bottom,
            flags,
        });
        normalized.push(NormalizedPortalStream {
            stream: s.clone(),
            origin_x: ox,
            origin_y: oy,
        });
    }

    (desktop_size, normalized, gfx_monitors)
}

/// Live XDG `RemoteDesktop` + `ScreenCast` portal session holding the `PipeWire`
/// remote descriptor, stream metadata, and EIS socket descriptor.
pub struct ActivePortalSession {
    /// File descriptor for connecting to the portal's `PipeWire` remote.
    pub pipewire_fd: OwnedFd,
    /// Primary `PipeWire` stream node identifier for video capture.
    pub node_id: u32,
    /// Initial reported video stream width in pixels.
    pub initial_width: u16,
    /// Initial reported video stream height in pixels.
    pub initial_height: u16,
    /// Optional compositor output mapping ID used to match EIS pointer regions.
    pub mapping_id: Option<String>,
    /// All selected video streams (one entry in single-monitor mode; multiple when `--multi-monitor`).
    pub streams: Vec<PortalStreamInfo>,
    /// Optional EIS Unix socket file descriptor for remote input injection.
    pub eis_fd: Option<OwnedFd>,
    /// Active D-Bus portal session closed explicitly on disconnect.
    session: Session<RemoteDesktop>,
}

impl ActivePortalSession {
    /// Explicitly closes the XDG `RemoteDesktop` portal session over D-Bus so the
    /// compositor releases the screencast/EIS resources cleanly before the next client.
    pub async fn close(self) {
        if let Err(err) = self.session.close().await {
            debug!(error = %err, "Closing XDG RemoteDesktop portal session returned error");
        }
    }
}

/// Selects input devices and screencast sources on a newly created portal session.
/// Returns `true` when an existing saved restore token was supplied to the portal.
async fn configure_portal_session(
    remote: &RemoteDesktop,
    screencast: &Screencast,
    session: &Session<RemoteDesktop>,
    config: &ResolvedConfig,
) -> Result<bool> {
    let restore_token = load_restore_token();
    let has_restore_token = restore_token.is_some();
    let devices = DeviceType::KEYBOARD | DeviceType::POINTER | DeviceType::TOUCHSCREEN;
    let device_opts = SelectDevicesOptions::default()
        .set_devices(devices)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(restore_token.as_deref());

    remote
        .select_devices(session, device_opts)
        .await
        .context("selecting RemoteDesktop devices")?
        .response()
        .context("RemoteDesktop SelectDevices response")?;

    let want_virtual = config.virtual_monitor.is_some()
        || matches!(
            config.mode,
            OperationMode::RemoteAccess | OperationMode::AdditionalDisplay
        );
    let source_types = if want_virtual {
        SourceType::VIRTUAL
    } else {
        SourceType::MONITOR
    };

    // Request cursor metadata (matches C++ KRdp) so KWin sends cursor bitmaps via
    // SPA_META_Cursor and the RDP client renders the exact Linux cursor locally.
    let source_opts = SelectSourcesOptions::default()
        .set_sources(source_types)
        .set_multiple(config.monitor_index.is_some() || config.multi_monitor)
        .set_cursor_mode(CursorMode::METADATA);

    screencast
        .select_sources(session, source_opts)
        .await
        .context("selecting ScreenCast sources")?
        .response()
        .context("ScreenCast SelectSources response")?;

    Ok(has_restore_token)
}

/// Resolves once the cancellation watch channel switches to `true`.
async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow_and_update() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Awaits `RemoteDesktop::start` with an approval timeout and cancellation watch,
/// returning an error if approval is cancelled or times out.
async fn await_portal_start(
    remote: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    mut cancel: watch::Receiver<bool>,
) -> Result<ashpd::desktop::remote_desktop::SelectedDevices> {
    tokio::select! {
        res = tokio::time::timeout(
            PORTAL_APPROVAL_TIMEOUT,
            remote.start(session, None, StartOptions::default()),
        ) => {
            res.map_or_else(
                |_| {
                    warn!(
                        timeout_secs = PORTAL_APPROVAL_TIMEOUT.as_secs(),
                        "Timed out waiting for XDG RemoteDesktop portal approval; closing portal session"
                    );
                    Err(anyhow::anyhow!(
                        "timed out waiting for XDG RemoteDesktop portal approval"
                    ))
                },
                |inner| {
                    inner
                        .context("starting RemoteDesktop portal session")
                        .and_then(|req| req.response().context("RemoteDesktop Start response"))
                },
            )
        }
        () = wait_for_cancel(&mut cancel) => {
            info!("Cancelled pending XDG RemoteDesktop portal prompt; closing portal session");
            Err(anyhow::anyhow!("XDG RemoteDesktop portal start cancelled"))
        }
    }
}

/// Extracts and filters `PortalStreamInfo` entries from a completed `RemoteDesktop::start` reply.
fn select_portal_streams(
    streams: &[ashpd::desktop::screencast::Stream],
    config: &ResolvedConfig,
) -> Vec<PortalStreamInfo> {
    let fallback_dims = config
        .virtual_monitor
        .as_ref()
        .map_or((1920u16, 1080u16), |vm| (vm.width, vm.height));
    let stream_infos: Vec<PortalStreamInfo> = streams
        .iter()
        .map(|s| {
            let (w, h) = s.size().map_or(fallback_dims, |(w, h)| {
                (
                    u16::try_from(w.max(1)).unwrap_or(1920),
                    u16::try_from(h.max(1)).unwrap_or(1080),
                )
            });
            let (x, y) = s.position().unwrap_or((0, 0));
            PortalStreamInfo {
                node_id: s.pipe_wire_node_id(),
                x,
                y,
                width: w,
                height: h,
                mapping_id: s.mapping_id().map(ToOwned::to_owned),
            }
        })
        .collect();

    if config.multi_monitor && config.monitor_index.is_none() && !stream_infos.is_empty() {
        stream_infos
    } else {
        let chosen_index = config
            .monitor_index
            .and_then(|idx| usize::try_from(idx).ok())
            .filter(|&idx| idx < stream_infos.len())
            .unwrap_or(0);
        stream_infos
            .get(chosen_index)
            .or_else(|| stream_infos.first())
            .cloned()
            .into_iter()
            .collect()
    }
}

/// Opens an XDG Desktop Portal `RemoteDesktop` + `ScreenCast` session matching the
/// behavior of C++ `KRdp`'s `PortalSession`.
///
/// Explicitly closes the D-Bus portal session if `cancel` fires or approval times out
/// so stale permission dialogs never accumulate on the desktop.
pub async fn start_portal_session(
    config: &ResolvedConfig,
    cancel: watch::Receiver<bool>,
) -> Result<ActivePortalSession> {
    let remote = RemoteDesktop::new()
        .await
        .context("connecting to org.freedesktop.portal.RemoteDesktop")?;
    let screencast = Screencast::new()
        .await
        .context("connecting to org.freedesktop.portal.ScreenCast")?;

    let session = remote
        .create_session(CreateSessionOptions::default())
        .await
        .context("creating RemoteDesktop portal session")?;

    let has_restore_token =
        match configure_portal_session(&remote, &screencast, &session, config).await {
            Ok(has_token) => has_token,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };

    info!(
        has_restore_token,
        "Requesting XDG RemoteDesktop + ScreenCast portal session (waiting for desktop approval if prompted)"
    );

    let started = match await_portal_start(&remote, &session, cancel).await {
        Ok(started) => started,
        Err(err) => {
            let _ = session.close().await;
            return Err(err);
        }
    };

    if let Some(token) = started.restore_token()
        && let Err(err) = save_restore_token(token)
    {
        warn!(error = %err, "Could not persist portal restorationToken");
    }

    let selected_streams = select_portal_streams(started.streams(), config);

    let Some(primary_stream) = selected_streams.first() else {
        bail!("XDG ScreenCast portal returned no video streams");
    };

    let node_id = primary_stream.node_id;
    let initial_width = primary_stream.width;
    let initial_height = primary_stream.height;
    let mapping_id = primary_stream.mapping_id.clone();

    let pipewire_fd = screencast
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .context("opening PipeWire remote fd from ScreenCast portal")?;

    let eis_fd = match remote
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await
    {
        Ok(fd) => Some(fd),
        Err(err) => {
            warn!(error = %err, "Portal ConnectToEIS failed; remote input will be unavailable");
            None
        }
    };

    info!(
        node_id,
        streams = selected_streams.len(),
        width = initial_width,
        height = initial_height,
        mapping_id = ?mapping_id,
        has_eis = eis_fd.is_some(),
        "Started XDG RemoteDesktop + ScreenCast portal session"
    );

    debug!("Portal session ready");
    Ok(ActivePortalSession {
        pipewire_fd,
        node_id,
        initial_width,
        initial_height,
        mapping_id,
        streams: selected_streams,
        eis_fd,
        session,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_cancel_resolves_when_signaled() {
        let (tx, mut rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_for_cancel(&mut rx).await;
        });
        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancel waiter should resolve promptly")
            .expect("cancel task should not panic");
    }

    #[test]
    fn normalizes_multi_monitor_portal_streams_with_negative_offsets() {
        let streams = vec![
            PortalStreamInfo {
                node_id: 10,
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                mapping_id: Some("left".to_string()),
            },
            PortalStreamInfo {
                node_id: 20,
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                mapping_id: Some("primary".to_string()),
            },
        ];
        let (size, norm, monitors) = normalize_portal_streams(&streams);
        assert_eq!(
            size,
            DesktopSize {
                width: 4480,
                height: 1440
            }
        );
        assert_eq!(norm.len(), 2);
        assert_eq!((norm[0].origin_x, norm[0].origin_y), (0, 0));
        assert_eq!((norm[1].origin_x, norm[1].origin_y), (1920, 0));
        assert_eq!(monitors[0].flags, MonitorFlags::empty());
        assert_eq!(monitors[1].flags, MonitorFlags::PRIMARY);
        assert_eq!(monitors[1].left, 1920);
        assert_eq!(monitors[1].right, 4479);
    }
}
