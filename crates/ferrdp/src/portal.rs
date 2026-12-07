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
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::cli::OperationMode;
use crate::config::{ResolvedConfig, load_restore_token, save_restore_token};

/// Maximum duration to wait for interactive XDG Desktop Portal approval before
/// closing the portal session so abandoned prompts do not stack up on the desktop.
const PORTAL_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Live XDG `RemoteDesktop` + `ScreenCast` portal session holding the `PipeWire`
/// remote descriptor, stream metadata, and EIS socket descriptor.
pub struct ActivePortalSession {
    /// File descriptor for connecting to the portal's `PipeWire` remote.
    pub pipewire_fd: OwnedFd,
    /// `PipeWire` stream node identifier for video capture.
    pub node_id: u32,
    /// Initial reported video stream width in pixels.
    pub initial_width: u16,
    /// Initial reported video stream height in pixels.
    pub initial_height: u16,
    /// Optional compositor output mapping ID used to match EIS pointer regions.
    pub mapping_id: Option<String>,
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
        .set_multiple(config.monitor_index.is_some())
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

    let streams = started.streams();
    let chosen_index = config
        .monitor_index
        .and_then(|idx| usize::try_from(idx).ok())
        .filter(|&idx| idx < streams.len())
        .unwrap_or(0);
    let Some(stream) = streams.get(chosen_index).or_else(|| streams.first()) else {
        bail!("XDG ScreenCast portal returned no video streams");
    };

    let node_id = stream.pipe_wire_node_id();
    let (initial_width, initial_height) = stream.size().map_or_else(
        || {
            config
                .virtual_monitor
                .as_ref()
                .map_or((1920, 1080), |vm| (vm.width, vm.height))
        },
        |(w, h)| {
            (
                u16::try_from(w.max(1)).unwrap_or(1920),
                u16::try_from(h.max(1)).unwrap_or(1080),
            )
        },
    );
    let mapping_id = stream.mapping_id().map(ToOwned::to_owned);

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
}
