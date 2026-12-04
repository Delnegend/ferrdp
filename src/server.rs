// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use ironrdp_server::{ConnectionHandler, PostConnectionAction, RdpServer};
use tracing::{info, warn};

use crate::audio::PipeWireSoundFactory;
use crate::auth::{MultiUserValidator, load_user_accounts};
use crate::cli::OperationMode;
use crate::clipboard::FerrdpCliprdrFactory;
use crate::config::ResolvedConfig;
use crate::display::{PortalDisplayHandler, SessionResetHandle};
use crate::egfx::{FerrdpGfxFactory, SharedEgfxState};
use crate::input::{RdpInputBridge, SharedInputSender};
use crate::tls::load_or_generate_tls;

struct SessionLifecycleHandler {
    mode: OperationMode,
    session_reset: SessionResetHandle,
}

impl ConnectionHandler for SessionLifecycleHandler {
    fn on_accept(&mut self, peer: SocketAddr) -> bool {
        info!(peer = %peer, mode = self.mode.as_str(), "Accepted RDP client connection");
        true
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&anyhow::Error>,
    ) -> PostConnectionAction {
        self.session_reset.reset();
        match error {
            Some(err) => {
                warn!(peer = %peer, ?duration, error = %err, "RDP client disconnected with error")
            }
            None => info!(peer = %peer, ?duration, "RDP client disconnected"),
        }
        PostConnectionAction::Continue
    }
}

/// Starts the pure-Rust `ironrdp-server` daemon and runs until `SIGINT`/`SIGTERM`.
pub async fn run_server(config: ResolvedConfig) -> Result<()> {
    if !config.has_any_auth_source() {
        bail!(
            "No users configured for login. Either pass --username/--password or configure users in ferrdprc or krdpserverrc."
        );
    }

    let accounts = load_user_accounts(&config).await?;
    if accounts.is_empty() && !config.system_user_enabled {
        bail!(
            "No usable user credentials loaded (check --username/--password, Secret Service ferrdp/KRDP entries, or SystemUserEnabled)."
        );
    }

    let tls_identity = load_or_generate_tls(
        &config.certificate,
        &config.certificate_key,
        config.autogenerate_certificates,
    )?;
    let tls_acceptor = tls_identity.make_acceptor()?;

    let validator = MultiUserValidator::new(accounts, config.system_user_enabled);
    let primary_creds = validator.primary_hybrid_credentials();

    let input_sender: SharedInputSender = Arc::new(RwLock::new(None));
    let suppressed = Arc::new(AtomicBool::new(false));
    let egfx_state = config.h264_enabled.then(SharedEgfxState::new);
    let (display, session_reset) = PortalDisplayHandler::new(
        config.clone(),
        Arc::clone(&suppressed),
        egfx_state.clone(),
        Arc::clone(&input_sender),
    );
    let input_handler = RdpInputBridge::new(input_sender);

    let listen_addr = SocketAddr::new(config.address, config.port);
    // Prefer Hybrid (CredSSP/NLA) whenever a stored/CLI credential is available so
    // Windows RDP clients show their native credential prompt; fall back to TLS + PAM
    // when authenticating purely against system PAM accounts.
    let use_hybrid = primary_creds.is_some();

    let mut builder = if use_hybrid {
        RdpServer::builder()
            .with_addr(listen_addr)
            .with_hybrid(tls_acceptor, tls_identity.pub_key)
            .with_input_handler(input_handler)
            .with_display_handler(display)
    } else {
        RdpServer::builder()
            .with_addr(listen_addr)
            .with_tls(tls_acceptor)
            .with_input_handler(input_handler)
            .with_display_handler(display)
            .with_credential_validator(Some(validator))
    };

    builder = builder
        .with_honor_client_desktop_size(true)
        .with_cliprdr_factory(Some(Box::new(FerrdpCliprdrFactory::new())))
        .with_display_suppressed_handle(suppressed)
        .with_connection_handler(Some(Box::new(SessionLifecycleHandler {
            mode: config.mode,
            session_reset,
        })));

    if let Some(shared_egfx) = egfx_state {
        builder = builder.with_gfx_factory(Some(Box::new(FerrdpGfxFactory::new(shared_egfx))));
    }

    if config.audio_enabled {
        builder = builder.with_sound_factory(Some(Box::new(PipeWireSoundFactory::new())));
    }

    let mut server = builder.build();
    let auth_mode = if use_hybrid && let Some(creds) = primary_creds {
        let user = creds.username.clone();
        server.set_credentials(Some(creds));
        format!("Hybrid/NLA (user={user})")
    } else {
        "TLS+PAM".to_string()
    };

    info!(
        addr = %listen_addr,
        mode = config.mode.as_str(),
        auth_mode = %auth_mode,
        quality = config.quality,
        h264_egfx = config.h264_enabled,
        audio = config.audio_enabled,
        "ferrdp listening for RDP connections"
    );

    tokio::select! {
        res = server.run() => {
            res?;
        }
        _ = shutdown_signal() => {
            info!("Shutdown signal received, stopping ferrdp");
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    let sigterm = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        () = ctrl_c => {}
        () = sigterm => {}
    }
}
