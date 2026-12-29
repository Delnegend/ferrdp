// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ironrdp_server::{Credentials, DesktopSize, RdpServer, TlsIdentityCtx};
use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{RwLock as AsyncRwLock, watch};
use tokio::task::{JoinHandle, LocalSet};
use tracing::{debug, info, warn};

use crate::audio::PipeWireSoundFactory;
use crate::audio_input::AudioInputDvcFactory;
use crate::auth::{MultiUserValidator, load_user_accounts};
use crate::clipboard::FerrdpCliprdrFactory;
use crate::config::ResolvedConfig;
use crate::display::{PortalDisplayHandler, SessionResetHandle};
use crate::egfx::{FerrdpGfxFactory, SharedEgfxState};
use crate::input::{RdpInputBridge, SharedInputSender};
use crate::rdpdr::RdpdrSvcFactory;
use crate::rdpei::RdpeiDvcFactory;
use crate::tls::load_or_generate_tls;

/// Maximum client-requested desktop dimension honored during connection negotiation.
const MAX_HONORED_DESKTOP_DIMENSION: u16 = 8192;

/// Maximum number of queued TCP connections on the listening socket.
const LISTENER_BACKLOG: u32 = 128;

/// Kernel `TCP_NOTSENT_LOWAT` threshold (128 KiB) preventing multi-megabyte video bursts
/// from piling up in the kernel TCP send queue ahead of audio without stalling normal P-frames.
const TCP_NOTSENT_LOWAT_BYTES: u32 = 128 * 1024;

/// Periodic interval for `MS-RDPBCGR` Auto-Detect RTT probes and `NetworkCharacteristicsResult` updates.
const AUTO_DETECT_RTT_PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// Cached authentication state that upgrades automatically once Secret Service unlocks.
#[derive(Clone)]
struct CachedAuthState {
    /// Shared TLS+PAM / configured-account credential validator.
    validator: Arc<MultiUserValidator>,
    /// Primary account credentials used when Hybrid/NLA (`CredSSP`) is active.
    primary_creds: Option<Credentials>,
}

/// Shared immutable server state cloned into each per-connection task.
#[derive(Clone)]
struct ConnectionContext {
    /// Resolved runtime configuration.
    config: ResolvedConfig,
    /// Bound RDP listening socket address.
    listen_addr: SocketAddr,
    /// Server TLS certificate, private key, and DER public key.
    tls_identity: Arc<TlsIdentityCtx>,
    /// Live authentication state refreshed lazily if Secret Service starts after `ferrdp`.
    auth_state: Arc<AsyncRwLock<CachedAuthState>>,
    /// Handle to the most recent connection so a new arrival cancels any stale portal prompt.
    latest_reset: Arc<Mutex<Option<SessionResetHandle>>>,
}

impl ConnectionContext {
    /// Returns the active validator and Hybrid/NLA credentials, re-querying Secret Service
    /// automatically when configured users were unavailable at startup (e.g. locked keyring).
    async fn resolve_auth(&self) -> CachedAuthState {
        let current = self.auth_state.read().await.clone();
        if current.primary_creds.is_some()
            || self.config.cli_credentials.is_some()
            || self.config.configured_users.is_empty()
        {
            return current;
        }

        let Ok(accounts) = load_user_accounts(&self.config).await else {
            return current;
        };
        if accounts.is_empty() {
            return current;
        }

        let validator = MultiUserValidator::new(accounts, self.config.system_user_enabled);
        let primary_creds = validator.primary_hybrid_credentials();
        let upgraded = CachedAuthState {
            validator,
            primary_creds,
        };
        if let Some(ref creds) = upgraded.primary_creds {
            info!(
                user = %creds.username,
                "Loaded stored credentials from Secret Service; upgraded to Hybrid/NLA"
            );
        }
        *self.auth_state.write().await = upgraded.clone();
        upgraded
    }
}

/// Starts the pure-Rust `ironrdp-server` daemon and runs until `SIGINT`/`SIGTERM`.
#[allow(clippy::future_not_send)]
pub async fn run_server(config: ResolvedConfig) -> Result<()> {
    if !config.has_any_auth_source() {
        bail!(
            "No users configured for login. Either pass --username/--password or configure users in ferrdprc or krdpserverrc."
        );
    }

    let accounts = load_user_accounts(&config).await?;
    if accounts.is_empty() && !config.system_user_enabled && config.configured_users.is_empty() {
        bail!(
            "No usable user credentials loaded (check --username/--password, Secret Service ferrdp/KRDP entries, or SystemUserEnabled)."
        );
    }
    if accounts.is_empty() && !config.configured_users.is_empty() {
        warn!(
            users = ?config.configured_users,
            "Secret Service credentials unavailable at startup; will retry automatically on incoming connections"
        );
    }

    let tls_identity = Arc::new(load_or_generate_tls(
        &config.certificate,
        &config.certificate_key,
        config.autogenerate_certificates,
    )?);
    // Validate that the TLS certificate/key pair builds an acceptor before listening.
    let _ = tls_identity.make_acceptor()?;

    let validator = MultiUserValidator::new(accounts, config.system_user_enabled);
    let primary_creds = validator.primary_hybrid_credentials();

    let listen_addr = SocketAddr::new(config.address, config.port);
    let listener = bind_tcp_listener(listen_addr)?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let auth_mode = describe_auth_mode(primary_creds.as_ref(), config.system_user_enabled);

    info!(
        addr = %listen_addr,
        mode = config.mode.as_str(),
        auth_mode = %auth_mode,
        quality = config.quality,
        h264_egfx = config.h264_enabled,
        audio = config.audio_enabled,
        udp = config.udp_enabled,
        "ferrdp listening for RDP connections"
    );

    let ctx = ConnectionContext {
        config,
        listen_addr,
        tls_identity,
        auth_state: Arc::new(AsyncRwLock::new(CachedAuthState {
            validator,
            primary_creds,
        })),
        latest_reset: Arc::new(Mutex::new(None)),
    };

    let local = LocalSet::new();

    local
        .run_until(async move {
            let mut active_tasks: Vec<JoinHandle<()>> = Vec::new();
            let shutdown = shutdown_signal();
            tokio::pin!(shutdown);

            loop {
                tokio::select! {
                    () = &mut shutdown => {
                        info!("Shutdown signal received, stopping ferrdp");
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, peer)) => {
                                active_tasks.retain(|handle| !handle.is_finished());
                                let conn_ctx = ctx.clone();
                                let conn_shutdown = shutdown_rx.clone();
                                active_tasks.push(tokio::task::spawn_local(async move {
                                    handle_connection(stream, peer, conn_ctx, conn_shutdown).await;
                                }));
                            }
                            Err(err) => {
                                warn!(error = %err, "Failed accepting incoming TCP connection");
                            }
                        }
                    }
                }
            }

            for handle in active_tasks {
                let _ = handle.await;
            }
        })
        .await;

    Ok(())
}

/// Formats a human-readable summary of the active startup authentication mode.
fn describe_auth_mode(primary_creds: Option<&Credentials>, system_user_enabled: bool) -> String {
    primary_creds.map_or_else(
        || {
            if system_user_enabled {
                "TLS+PAM (waiting for Secret Service)".to_string()
            } else {
                "waiting for Secret Service".to_string()
            }
        },
        |creds| format!("Hybrid/NLA (user={})", creds.username),
    )
}

/// Binds the TCP listening socket with `SO_REUSEADDR` and `SO_KEEPALIVE`.
fn bind_tcp_listener(addr: SocketAddr) -> Result<TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4().context("creating IPv4 socket")?,
        SocketAddr::V6(_) => TcpSocket::new_v6().context("creating IPv6 socket")?,
    };
    socket.set_reuseaddr(true).context("setting SO_REUSEADDR")?;
    socket.set_keepalive(true).context("setting SO_KEEPALIVE")?;
    socket
        .bind(addr)
        .with_context(|| format!("binding RDP listen address {addr}"))?;
    socket
        .listen(LISTENER_BACKLOG)
        .context("starting RDP TCP listener")
}

/// Configures low-latency TCP options (`TCP_NODELAY` and `TCP_NOTSENT_LOWAT`) on an
/// accepted client connection so audio waves are not trapped behind queued video bursts.
fn configure_client_socket(stream: &TcpStream) {
    if let Err(err) = stream.set_nodelay(true) {
        debug!(error = %err, "Failed setting TCP_NODELAY on client socket");
    }
    let sock = SockRef::from(stream);
    if let Err(err) = sock.set_tcp_notsent_lowat(TCP_NOTSENT_LOWAT_BYTES) {
        debug!(error = %err, "Failed setting TCP_NOTSENT_LOWAT on client socket");
    }
}

/// Runs an isolated `RdpServer` instance for a single accepted TCP client and tears
/// down its portal, `PipeWire`, and EIS resources once the connection ends.
#[allow(clippy::future_not_send)]
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    ctx: ConnectionContext,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    configure_client_socket(&stream);
    info!(
        peer = %peer,
        mode = ctx.config.mode.as_str(),
        "Accepted RDP client connection"
    );

    let auth = ctx.resolve_auth().await;
    let input_sender: SharedInputSender = Arc::new(RwLock::new(None));
    let egfx_state = ctx.config.h264_enabled.then(SharedEgfxState::new);
    let (display, session_reset) = PortalDisplayHandler::new(
        ctx.config.clone(),
        egfx_state.clone(),
        Arc::clone(&input_sender),
    );
    // Cancel any previous connection's still-pending portal approval dialog so
    // reconnecting clients never stack multiple KDE permission popups.
    if let Ok(mut prev_slot) = ctx.latest_reset.lock()
        && let Some(prev) = prev_slot.replace(session_reset.clone())
    {
        prev.cancel_pending_portal();
    }
    let input_handler = RdpInputBridge::new(Arc::clone(&input_sender));

    let tls_acceptor = match ctx.tls_identity.make_acceptor() {
        Ok(acceptor) => acceptor,
        Err(err) => {
            warn!(peer = %peer, error = %err, "Failed building TLS acceptor for connection");
            return;
        }
    };

    // Prefer Hybrid (CredSSP/NLA) whenever a stored/CLI credential is available so
    // Windows RDP clients show their native credential prompt; fall back to TLS + PAM
    // when authenticating purely against system PAM accounts.
    let mut builder = if auth.primary_creds.is_some() {
        RdpServer::builder()
            .with_addr(ctx.listen_addr)
            .with_hybrid(tls_acceptor, ctx.tls_identity.pub_key.clone())
            .with_input_handler(input_handler)
            .with_display_handler(display)
    } else {
        RdpServer::builder()
            .with_addr(ctx.listen_addr)
            .with_tls(tls_acceptor)
            .with_input_handler(input_handler)
            .with_display_handler(display)
            .with_credential_validator(Some(auth.validator))
    };

    builder = builder
        .with_honor_client_desktop_size(Some(DesktopSize {
            width: MAX_HONORED_DESKTOP_DIMENSION,
            height: MAX_HONORED_DESKTOP_DIMENSION,
        }))
        .with_cliprdr_factory(Some(Box::new(FerrdpCliprdrFactory::new())))
        .with_dynamic_channel_factory(Box::new(RdpeiDvcFactory::new(input_sender)));

    if let Some(shared_egfx) = egfx_state {
        builder = builder.with_gfx_factory(Some(Box::new(FerrdpGfxFactory::new(shared_egfx))));
    }

    if ctx.config.audio_enabled {
        builder = builder.with_sound_factory(Some(Box::new(PipeWireSoundFactory::new())));
    }
    if ctx.config.mic_enabled {
        builder = builder.with_dynamic_channel_factory(Box::new(AudioInputDvcFactory));
    }
    let rdpdr_sender_handle = if ctx.config.drives_enabled {
        let (factory, sender_handle) = RdpdrSvcFactory::new();
        builder = builder.with_static_channel_factory(Box::new(factory));
        Some(sender_handle)
    } else {
        None
    };

    if ctx.config.udp_enabled {
        builder = builder.with_udp_transport(ctx.listen_addr);
    }

    let mut server = builder.build();
    if let Some(handle) = rdpdr_sender_handle {
        handle.set_sender(server.event_sender().clone());
    }
    server.enable_autodetect();
    server.enable_rtt_probes(AUTO_DETECT_RTT_PROBE_INTERVAL);
    server.set_connection_local_addr(stream.local_addr().ok());
    if let Some(creds) = auth.primary_creds {
        server.set_credentials(Some(creds));
    }

    let started = Instant::now();
    let outcome = tokio::select! {
        res = server.run_connection(stream) => Some(res),
        () = wait_for_shutdown(&mut shutdown_rx) => {
            session_reset.cancel_pending_portal();
            None
        }
    };

    // Drop `RdpServer` before awaiting `session_reset` so static channels (PipeWire
    // audio, EGFX DVC, clipboard) stop cleanly before we close PipeWire video, EIS,
    // and the XDG RemoteDesktop portal session.
    drop(server);
    session_reset.reset().await;

    let duration = started.elapsed();
    match outcome {
        Some(Ok(())) => info!(peer = %peer, ?duration, "RDP client disconnected"),
        Some(Err(err)) => {
            warn!(peer = %peer, ?duration, error = %err, "RDP client disconnected with error");
        }
        None => debug!(peer = %peer, ?duration, "Closed RDP client connection on shutdown"),
    }
}

/// Resolves once the shared shutdown broadcast flag flips to `true`.
async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// Resolves when the process receives `SIGINT` (`Ctrl+C`) or `SIGTERM`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn configures_low_latency_tcp_options_on_client_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let _client = client.unwrap();
        let (server_stream, _) = accepted.unwrap();

        configure_client_socket(&server_stream);

        assert!(server_stream.nodelay().unwrap());
        let sock = SockRef::from(&server_stream);
        assert_eq!(sock.tcp_notsent_lowat().unwrap(), TCP_NOTSENT_LOWAT_BYTES);
    }

    #[test]
    fn autodetect_builds_netchar_results_and_measures_burst_bandwidth() {
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectRequest, AutoDetectResponse, BW_RESULTS_CONTINUOUS, NETCHAR_RESULT_ALL,
        };
        use ironrdp_server::autodetect::{AutoDetectManager, AutoDetectOutcome};

        let mut mgr = AutoDetectManager::new();
        assert!(mgr.build_netchar_result(0).is_none());

        let rtt_req = mgr.send_rtt_request(100);
        let outcome = mgr.handle_response(
            &AutoDetectResponse::RttResponse {
                sequence_number: rtt_req.sequence_number(),
            },
            112,
        );
        assert_eq!(outcome, AutoDetectOutcome::Rtt(12));
        // Upstream waits until both RTT and bandwidth are measured before emitting a netchar result.
        assert!(mgr.build_netchar_result(1_500).is_none());

        let bw_start = mgr
            .begin_bandwidth_measure(200_000, 2_000)
            .expect("initial bandwidth burst start");
        let bw_stop = mgr
            .end_bandwidth_measure()
            .expect("matching bandwidth burst stop");
        assert_eq!(bw_start.sequence_number(), bw_stop.sequence_number());

        // Real burst: 250_000 bytes / 20 ms = 100_000 kbps (100 Mbps).
        let bw_outcome = mgr.handle_response(
            &AutoDetectResponse::BandwidthMeasureResults {
                sequence_number: bw_start.sequence_number(),
                response_type: BW_RESULTS_CONTINUOUS,
                time_delta_ms: 20,
                byte_count: 250_000,
            },
            2_050,
        );
        assert_eq!(bw_outcome, AutoDetectOutcome::Bandwidth(Some(100_000)));
        let full = mgr
            .build_netchar_result(3_500)
            .expect("full netchar result");
        assert!(matches!(
            full,
            AutoDetectRequest::NetworkCharacteristicsResult {
                request_type: NETCHAR_RESULT_ALL,
                base_rtt_ms: Some(12),
                bandwidth_kbps: Some(100_000),
                ..
            }
        ));
    }

    /// Test-only TLS verifier accepting our locally generated self-signed certificate.
    #[derive(Debug)]
    struct AcceptSelfSignedCert;

    impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AcceptSelfSignedCert {
        fn verify_server_cert(
            &self,
            _end_entity: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
            _server_name: &tokio_rustls::rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: tokio_rustls::rustls::pki_types::UnixTime,
        ) -> std::result::Result<
            tokio_rustls::rustls::client::danger::ServerCertVerified,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _dss: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> std::result::Result<
            tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _dss: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> std::result::Result<
            tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
            use tokio_rustls::rustls::SignatureScheme;
            vec![
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::ED25519,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PKCS1_SHA256,
            ]
        }
    }

    /// Builds a `TlsConnector` accepting self-signed loopback test certificates.
    fn make_test_tls_connector() -> tokio_rustls::TlsConnector {
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        let cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptSelfSignedCert))
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
    }

    /// Minimal in-memory `RdpServerDisplay` for exercising full `RdpServer` + TLS contract wiring
    /// without a Wayland compositor or XDG Portal session.
    struct StubDisplay;

    #[async_trait::async_trait]
    impl ironrdp_server::RdpServerDisplay for StubDisplay {
        async fn size(&mut self) -> ironrdp_server::DesktopSize {
            ironrdp_server::DesktopSize {
                width: 640,
                height: 480,
            }
        }

        async fn updates(
            &mut self,
            _ctx: ironrdp_server::DisplayContext,
        ) -> ironrdp_server::ServerResult<Box<dyn ironrdp_server::RdpServerDisplayUpdates>>
        {
            /// Idle display updates stream that stays open until dropped.
            struct IdleUpdates;

            #[async_trait::async_trait]
            impl ironrdp_server::RdpServerDisplayUpdates for IdleUpdates {
                async fn next_update(
                    &mut self,
                ) -> ironrdp_server::ServerResult<Option<ironrdp_server::DisplayUpdate>>
                {
                    std::future::pending().await
                }
            }

            Ok(Box::new(IdleUpdates))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rdp_server_completes_x224_negotiation_and_tls_upgrade_with_all_channel_factories() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_rustls::rustls::pki_types::ServerName;

        let tmp = tempfile::tempdir().unwrap();
        let cert_path = tmp.path().join("contract.crt");
        let key_path = tmp.path().join("contract.key");
        let tls_identity = load_or_generate_tls(&cert_path, &key_path, true).unwrap();
        let tls_acceptor = tls_identity.make_acceptor().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let input_sender: SharedInputSender = Arc::new(RwLock::new(None));
        let (rdpdr_factory, rdpdr_sender) = RdpdrSvcFactory::new();

        let mut server = RdpServer::builder()
            .with_addr(addr)
            .with_tls(tls_acceptor)
            .with_input_handler(RdpInputBridge::new(Arc::clone(&input_sender)))
            .with_display_handler(StubDisplay)
            .with_honor_client_desktop_size(Some(DesktopSize {
                width: MAX_HONORED_DESKTOP_DIMENSION,
                height: MAX_HONORED_DESKTOP_DIMENSION,
            }))
            .with_cliprdr_factory(Some(Box::new(FerrdpCliprdrFactory::new())))
            .with_gfx_factory(Some(Box::new(
                FerrdpGfxFactory::new(SharedEgfxState::new()),
            )))
            .with_sound_factory(Some(Box::new(PipeWireSoundFactory::new())))
            .with_dynamic_channel_factory(Box::new(AudioInputDvcFactory))
            .with_dynamic_channel_factory(Box::new(RdpeiDvcFactory::new(input_sender)))
            .with_static_channel_factory(Box::new(rdpdr_factory))
            .build();
        rdpdr_sender.set_sender(server.event_sender().clone());
        server.enable_autodetect();

        let local = LocalSet::new();
        local
            .run_until(async move {
                let server_task = tokio::task::spawn_local(async move {
                    let (server_stream, _) = listener.accept().await.unwrap();
                    let _ = server.run_connection(server_stream).await;
                });

                let mut client = TcpStream::connect(addr).await.unwrap();
                // TPKT (len=19) + X.224 Connection Request + RDP_NEG_REQ (PROTOCOL_SSL = 0x01).
                let x224_cr: [u8; 19] = [
                    0x03, 0x00, 0x00, 0x13, // TPKT header (v3, len=19)
                    0x0E, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00, // X.224 CR TPDU
                    0x01, 0x00, 0x08, 0x00, // TYPE_RDP_NEG_REQ, flags=0, len=8
                    0x01, 0x00, 0x00, 0x00, // requestedProtocols = PROTOCOL_SSL
                ];
                client.write_all(&x224_cr).await.unwrap();

                let mut resp = [0u8; 19];
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    client.read_exact(&mut resp),
                )
                .await
                .expect("X.224 CC timeout")
                .unwrap();
                // Expect TPKT v3, X.224 CC (0xD0), RDP_NEG_RSP (0x02), selected PROTOCOL_SSL (0x01).
                assert_eq!(&resp[0..4], &[0x03, 0x00, 0x00, 0x13]);
                assert_eq!(resp[5], 0xD0);
                assert_eq!(resp[11], 0x02);
                assert_eq!(&resp[15..19], &[0x01, 0x00, 0x00, 0x00]);

                let connector = make_test_tls_connector();
                let server_name = ServerName::try_from("localhost").unwrap();
                let tls_stream = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    connector.connect(server_name, client),
                )
                .await
                .expect("TLS upgrade timeout")
                .expect("TLS upgrade over negotiated RDP socket must succeed");
                drop(tls_stream);

                tokio::time::timeout(std::time::Duration::from_secs(3), server_task)
                    .await
                    .expect("server task should exit cleanly on client disconnect")
                    .unwrap();
            })
            .await;
    }
}
