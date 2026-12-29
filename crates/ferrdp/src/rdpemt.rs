// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! `MS-RDPEMT` (RDP Multitransport) tunnel framing over TLS-on-`MS-RDPEUDP`.
//!
//! Authenticates incoming UDP-TLS connections against the `(RequestID, SecurityCookie)`
//! pair previously sent over the TCP MCS message channel (`MultitransportRequestPdu`),
//! then bridges raw unframed `DRDYNVC` PDUs over `RDP_TUNNEL_DATA` frames.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ironrdp_server::tokio_rustls::TlsAcceptor;
use ironrdp_server::{TlsIdentityCtx, UdpBootstrap, UdpTunnel, UdpTunnelPacket};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::rdpeudp::{RdpeudpStream, UdpMuxListener, fill_random_bytes};

/// `MS-RDPEMT` fixed minimum `RDP_TUNNEL_HEADER` length in bytes.
pub const TUNNEL_HEADER_LEN: usize = 4;
/// Payload length of `RDP_TUNNEL_CREATEREQUEST` (`RequestID` + `Reserved` + `SecurityCookie`).
pub const CREATE_REQUEST_PAYLOAD_LEN: usize = 24;
/// Payload length of `RDP_TUNNEL_CREATERESPONSE` (`HrResponse`).
pub const CREATE_RESPONSE_PAYLOAD_LEN: usize = 4;

/// `MS-RDPEMT` action: client tunnel creation request (`RDP_TUNNEL_ACTION_CREATEREQUEST`).
pub const ACTION_CREATE_REQUEST: u8 = 0x00;
/// `MS-RDPEMT` action: server tunnel creation response (`RDP_TUNNEL_ACTION_CREATERESPONSE`).
pub const ACTION_CREATE_RESPONSE: u8 = 0x01;
/// `MS-RDPEMT` action: tunnel data payload (`RDP_TUNNEL_ACTION_DATA`).
pub const ACTION_DATA: u8 = 0x02;

/// `HRESULT` indicating tunnel creation succeeded (`S_OK`).
pub const HRESULT_S_OK: u32 = 0x0000_0000;
/// `HRESULT` indicating tunnel creation was rejected (`E_ABORT`).
pub const HRESULT_E_ABORT: u32 = 0x8000_4004;

/// Timeout for TLS + `RDP_TUNNEL_CREATEREQUEST` handshake on an accepted `MS-RDPEUDP` stream.
const TUNNEL_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum number of queued outgoing DVC payloads coalesced into a single TLS flush.
const MAX_COALESCED_WRITES: usize = 16;

/// Decoded `MS-RDPEMT` tunnel PDU (`MS-RDPEMT` 2.2.1 / 2.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelPdu {
    /// Client tunnel creation request carrying the correlation ID and security cookie.
    CreateRequest {
        /// Request ID originally sent by the server in `MultitransportRequestPdu`.
        request_id: u32,
        /// Reserved 32-bit field (normally zero).
        reserved: u32,
        /// 16-byte random security cookie authenticating the tunnel.
        security_cookie: [u8; 16],
    },
    /// Server response confirming (`S_OK`) or rejecting (`E_ABORT`) the tunnel.
    CreateResponse {
        /// Little-endian Windows `HRESULT`.
        hr_response: u32,
    },
    /// Raw unframed `DRDYNVC` PDU carried inside `RDP_TUNNEL_DATA` along with optional
    /// `RDP_TUNNEL_SUBHEADER` blocks (`[MS-RDPEMT]` 2.2.1.1.1).
    Data {
        /// Encoded `RDP_TUNNEL_SUBHEADER` blocks (each begins with `SubHeaderLength`,
        /// `SubHeaderType`, followed by `SubHeaderData`).
        subheaders: Vec<Vec<u8>>,
        /// Higher-layer unframed `DRDYNVC` payload (may be empty for subheader-only PDUs).
        payload: Vec<u8>,
    },
}

impl TunnelPdu {
    /// Constructs a plain `RDP_TUNNEL_DATA` PDU with no subheaders.
    #[cfg(test)]
    #[must_use]
    pub const fn data(payload: Vec<u8>) -> Self {
        Self::Data {
            subheaders: Vec::new(),
            payload,
        }
    }
}

/// Parses concatenated `RDP_TUNNEL_SUBHEADER` blocks (`[MS-RDPEMT]` 2.2.1.1.1) from
/// the variable-length `SubHeaders` slice of an `RDP_TUNNEL_HEADER`.
fn parse_tunnel_subheaders(sub: &[u8]) -> Vec<Vec<u8>> {
    let mut subheaders = Vec::new();
    let mut offset = 0usize;
    while offset < sub.len() {
        let remaining = sub.len().saturating_sub(offset);
        if remaining < 2 {
            debug!(
                remaining,
                "Ignoring trailing truncated RDPEMT tunnel subheader bytes"
            );
            break;
        }
        let Some(&len_byte) = sub.get(offset) else {
            break;
        };
        let len = usize::from(len_byte);
        if len < 2 || len > remaining {
            debug!(
                len,
                remaining, "Ignoring non-standard RDPEMT tunnel subheader length"
            );
            break;
        }
        if let Some(slice) = sub.get(offset..offset.saturating_add(len)) {
            subheaders.push(slice.to_vec());
        }
        offset = offset.saturating_add(len);
    }
    subheaders
}

/// Reads a single `MS-RDPEMT` PDU from `reader`, returning `Ok(None)` on clean EOF.
pub async fn read_tunnel_pdu<R>(reader: &mut R) -> Result<Option<TunnelPdu>>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; TUNNEL_HEADER_LEN];
    let first_byte = match reader.read(&mut header[..1]).await {
        Ok(0) => return Ok(None),
        Ok(n) => n,
        Err(err) => return Err(err).context("reading RDPEMT tunnel header"),
    };
    if first_byte < 1 {
        return Ok(None);
    }
    reader
        .read_exact(&mut header[1..])
        .await
        .context("reading remainder of RDPEMT tunnel header")?;

    let action = header[0] & 0x0F;
    let payload_len = usize::from(u16::from_le_bytes([header[1], header[2]]));
    let header_len = usize::from(header[3]);
    if header_len < TUNNEL_HEADER_LEN {
        bail!("invalid RDPEMT header length {header_len}");
    }

    // Parse optional `RDP_TUNNEL_SUBHEADER` blocks (`[MS-RDPEMT]` 2.2.1.1.1).
    let subheader_len = header_len.saturating_sub(TUNNEL_HEADER_LEN);
    let subheaders = if subheader_len > 0 {
        let mut sub = vec![0u8; subheader_len];
        reader
            .read_exact(&mut sub)
            .await
            .context("reading RDPEMT tunnel subheaders")?;
        parse_tunnel_subheaders(&sub)
    } else {
        Vec::new()
    };

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .context("reading RDPEMT tunnel payload")?;
    }

    match action {
        ACTION_CREATE_REQUEST => {
            if payload.len() < CREATE_REQUEST_PAYLOAD_LEN {
                bail!(
                    "RDPEMT CREATEREQUEST payload too short ({} bytes)",
                    payload.len()
                );
            }
            let Some(request_id_bytes) = payload.get(0..4) else {
                bail!("missing request_id bytes");
            };
            let Some(reserved_bytes) = payload.get(4..8) else {
                bail!("missing reserved bytes");
            };
            let Some(cookie_bytes) = payload.get(8..24) else {
                bail!("missing security_cookie bytes");
            };
            let mut request_id_arr = [0u8; 4];
            request_id_arr.copy_from_slice(request_id_bytes);
            let mut reserved_arr = [0u8; 4];
            reserved_arr.copy_from_slice(reserved_bytes);
            let mut security_cookie = [0u8; 16];
            security_cookie.copy_from_slice(cookie_bytes);
            Ok(Some(TunnelPdu::CreateRequest {
                request_id: u32::from_le_bytes(request_id_arr),
                reserved: u32::from_le_bytes(reserved_arr),
                security_cookie,
            }))
        }
        ACTION_CREATE_RESPONSE => {
            if payload.len() < CREATE_RESPONSE_PAYLOAD_LEN {
                bail!(
                    "RDPEMT CREATERESPONSE payload too short ({} bytes)",
                    payload.len()
                );
            }
            let Some(hr_bytes) = payload.get(0..4) else {
                bail!("missing hr_response bytes");
            };
            let mut hr_arr = [0u8; 4];
            hr_arr.copy_from_slice(hr_bytes);
            Ok(Some(TunnelPdu::CreateResponse {
                hr_response: u32::from_le_bytes(hr_arr),
            }))
        }
        ACTION_DATA => Ok(Some(TunnelPdu::Data {
            subheaders,
            payload,
        })),
        other => bail!("unsupported RDPEMT tunnel action 0x{other:02x}"),
    }
}

/// Encodes a single `MS-RDPEMT` PDU into `writer` without flushing.
pub async fn write_tunnel_pdu<W>(writer: &mut W, pdu: &TunnelPdu) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let header_len_u8 = u8::try_from(TUNNEL_HEADER_LEN).unwrap_or(4);
    match pdu {
        TunnelPdu::CreateRequest {
            request_id,
            reserved,
            security_cookie,
        } => {
            let payload_len = u16::try_from(CREATE_REQUEST_PAYLOAD_LEN)
                .context("CREATEREQUEST payload length overflow")?;
            let len_bytes = payload_len.to_le_bytes();
            let mut frame = [0u8; TUNNEL_HEADER_LEN + CREATE_REQUEST_PAYLOAD_LEN];
            frame[0] = ACTION_CREATE_REQUEST;
            frame[1] = len_bytes[0];
            frame[2] = len_bytes[1];
            frame[3] = header_len_u8;
            frame[4..8].copy_from_slice(&request_id.to_le_bytes());
            frame[8..12].copy_from_slice(&reserved.to_le_bytes());
            frame[12..28].copy_from_slice(security_cookie);
            writer
                .write_all(&frame)
                .await
                .context("writing RDPEMT CREATEREQUEST")?;
        }
        TunnelPdu::CreateResponse { hr_response } => {
            let payload_len = u16::try_from(CREATE_RESPONSE_PAYLOAD_LEN)
                .context("CREATERESPONSE payload length overflow")?;
            let len_bytes = payload_len.to_le_bytes();
            let mut frame = [0u8; TUNNEL_HEADER_LEN + CREATE_RESPONSE_PAYLOAD_LEN];
            frame[0] = ACTION_CREATE_RESPONSE;
            frame[1] = len_bytes[0];
            frame[2] = len_bytes[1];
            frame[3] = header_len_u8;
            frame[4..8].copy_from_slice(&hr_response.to_le_bytes());
            writer
                .write_all(&frame)
                .await
                .context("writing RDPEMT CREATERESPONSE")?;
        }
        TunnelPdu::Data {
            subheaders,
            payload,
        } => {
            let payload_len =
                u16::try_from(payload.len()).context("RDPEMT DATA payload exceeds u16::MAX")?;
            let mut subheader_bytes = 0usize;
            for sub in subheaders {
                if sub.len() < 2 || sub.first().copied().map(usize::from) != Some(sub.len()) {
                    bail!("invalid RDPEMT tunnel subheader ({} bytes)", sub.len());
                }
                subheader_bytes = subheader_bytes.saturating_add(sub.len());
            }
            let total_header_len = u8::try_from(TUNNEL_HEADER_LEN.saturating_add(subheader_bytes))
                .context("RDPEMT DATA header + subheaders exceeds u8::MAX")?;
            let len_bytes = payload_len.to_le_bytes();
            let header = [ACTION_DATA, len_bytes[0], len_bytes[1], total_header_len];
            writer
                .write_all(&header)
                .await
                .context("writing RDPEMT DATA header")?;
            for sub in subheaders {
                writer
                    .write_all(sub)
                    .await
                    .context("writing RDPEMT DATA subheader")?;
            }
            if !payload.is_empty() {
                writer
                    .write_all(payload)
                    .await
                    .context("writing RDPEMT DATA payload")?;
            }
        }
    }
    Ok(())
}

/// Registry key matching an incoming `RDP_TUNNEL_CREATEREQUEST` to a waiting TCP RDP session.
type PendingKey = (u32, [u8; 16]);

/// Shared table mapping pending `(request_id, security_cookie)` pairs to waiting TCP sessions.
#[derive(Clone, Default)]
pub struct UdpTransportRegistry {
    /// Monotonic counter generating distinct non-zero request IDs.
    next_request_id: Arc<AtomicU32>,
    /// Active awaiting sessions keyed by `(request_id, security_cookie)`.
    pending: Arc<Mutex<HashMap<PendingKey, oneshot::Sender<UdpTunnel>>>>,
}

impl UdpTransportRegistry {
    /// Creates an empty multitransport registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_request_id: Arc::new(AtomicU32::new(1)),
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Registers a new pending UDP tunnel bootstrap entry for a TCP RDP connection.
    #[must_use]
    pub fn register(&self) -> (UdpPendingRegistration, oneshot::Receiver<UdpTunnel>) {
        let mut request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        if request_id == 0 {
            request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        }
        let mut security_cookie = [0u8; 16];
        fill_random_bytes(&mut security_cookie);

        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending.lock() {
            guard.insert((request_id, security_cookie), tx);
        }

        let reg = UdpPendingRegistration {
            request_id,
            security_cookie,
            registry: self.clone(),
        };
        (reg, rx)
    }

    /// Registers a pending slot and packages it as an `ironrdp-server` [`UdpBootstrap`].
    #[must_use]
    pub fn register_bootstrap(&self) -> (UdpPendingRegistration, UdpBootstrap) {
        let (reg, tunnel_rx) = self.register();
        let bootstrap = UdpBootstrap {
            request_id: reg.request_id(),
            security_cookie: reg.security_cookie(),
            tunnel_rx,
        };
        (reg, bootstrap)
    }

    /// Consumes a pending tunnel slot if `(request_id, security_cookie)` matches.
    fn take(
        &self,
        request_id: u32,
        security_cookie: [u8; 16],
    ) -> Option<oneshot::Sender<UdpTunnel>> {
        self.pending
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&(request_id, security_cookie)))
    }
}

/// RAII guard for a pending UDP multitransport request; cleans up automatically on drop.
pub struct UdpPendingRegistration {
    /// Request ID advertised in `MultitransportRequestPdu`.
    request_id: u32,
    /// Random 16-byte cookie advertised in `MultitransportRequestPdu`.
    security_cookie: [u8; 16],
    /// Parent registry used for automatic cleanup on drop.
    registry: UdpTransportRegistry,
}

impl UdpPendingRegistration {
    /// Returns the `RequestID` to send in `MultitransportRequestPdu`.
    #[must_use]
    pub const fn request_id(&self) -> u32 {
        self.request_id
    }

    /// Returns the 16-byte `SecurityCookie` to send in `MultitransportRequestPdu`.
    #[must_use]
    pub const fn security_cookie(&self) -> [u8; 16] {
        self.security_cookie
    }
}

impl Drop for UdpPendingRegistration {
    fn drop(&mut self) {
        let _ = self.registry.take(self.request_id, self.security_cookie);
    }
}

/// Accepts `MS-RDPEUDP` streams, negotiates TLS + `MS-RDPEMT`, and hands matched tunnels to
/// their corresponding TCP RDP sessions via `registry`.
pub async fn run_rdpemt_listener(
    mut mux: UdpMuxListener,
    tls_identity: Arc<TlsIdentityCtx>,
    registry: UdpTransportRegistry,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let accepted = tokio::select! {
            res = mux.accept() => res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        let Some((peer, stream)) = accepted else {
            break;
        };

        let tls_acceptor = match tls_identity.make_acceptor() {
            Ok(acceptor) => acceptor,
            Err(err) => {
                warn!(peer = %peer, error = %err, "Failed creating TLS acceptor for RDPEMT tunnel");
                continue;
            }
        };

        let reg = registry.clone();
        let conn_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(err) =
                handle_rdpemt_connection(peer, stream, tls_acceptor, reg, conn_shutdown).await
            {
                warn!(peer = %peer, error = format!("{err:#}"), "RDPEMT UDP tunnel failed");
            }
        });
    }
}

/// Performs TLS + `RDP_TUNNEL_CREATEREQUEST` authentication and pumps `RDP_TUNNEL_DATA` PDUs.
async fn handle_rdpemt_connection(
    peer: SocketAddr,
    rdpeudp_stream: RdpeudpStream,
    tls_acceptor: TlsAcceptor,
    registry: UdpTransportRegistry,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let mut tls_stream = tokio::time::timeout(
        TUNNEL_HANDSHAKE_TIMEOUT,
        tls_acceptor.accept(rdpeudp_stream),
    )
    .await
    .context("TLS handshake over RDPEUDP timed out")?
    .context("TLS handshake over RDPEUDP failed")?;

    let first_pdu =
        tokio::time::timeout(TUNNEL_HANDSHAKE_TIMEOUT, read_tunnel_pdu(&mut tls_stream))
            .await
            .context("waiting for RDPEMT CREATEREQUEST timed out")??
            .context("EOF before RDPEMT CREATEREQUEST")?;

    let TunnelPdu::CreateRequest {
        request_id,
        security_cookie,
        ..
    } = first_pdu
    else {
        bail!("expected RDPEMT CREATEREQUEST as first tunnel PDU");
    };

    let Some(deliver_tx) = registry.take(request_id, security_cookie) else {
        warn!(
            peer = %peer,
            request_id,
            "Rejected RDPEMT tunnel: unknown request_id or security_cookie"
        );
        let _ = write_tunnel_pdu(
            &mut tls_stream,
            &TunnelPdu::CreateResponse {
                hr_response: HRESULT_E_ABORT,
            },
        )
        .await;
        let _ = tls_stream.flush().await;
        return Ok(());
    };

    write_tunnel_pdu(
        &mut tls_stream,
        &TunnelPdu::CreateResponse {
            hr_response: HRESULT_S_OK,
        },
    )
    .await?;
    tls_stream
        .flush()
        .await
        .context("flushing RDPEMT CREATERESPONSE")?;

    let (out_tx, out_rx) = mpsc::unbounded_channel::<UdpTunnelPacket>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<UdpTunnelPacket>();
    if deliver_tx
        .send(UdpTunnel {
            tx: out_tx,
            rx: in_rx,
        })
        .is_err()
    {
        debug!(peer = %peer, request_id, "TCP session closed before UDP tunnel attached");
        return Ok(());
    }

    info!(peer = %peer, request_id, "Authenticated MS-RDPEMT reliable UDP tunnel");
    pump_rdpemt_data(peer, tls_stream, in_tx, out_rx, shutdown_rx).await;
    Ok(())
}

/// Pumps bidirectional `RDP_TUNNEL_DATA` PDUs (including `RDP_TUNNEL_SUBHEADER` blocks)
/// between an authenticated TLS stream and `RdpServer` until either side closes or shutdown fires.
async fn pump_rdpemt_data<S>(
    peer: SocketAddr,
    tls_stream: S,
    in_tx: mpsc::UnboundedSender<UdpTunnelPacket>,
    mut out_rx: mpsc::UnboundedReceiver<UdpTunnelPacket>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut tls_read, mut tls_write) = tokio::io::split(tls_stream);

    // Pump incoming RDP_TUNNEL_DATA from UDP -> TCP RdpServer.
    let read_task = async {
        loop {
            match read_tunnel_pdu(&mut tls_read).await {
                Ok(Some(TunnelPdu::Data {
                    subheaders,
                    payload,
                })) => {
                    if in_tx
                        .send(UdpTunnelPacket {
                            subheaders,
                            payload,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(_)) => {
                    debug!(peer = %peer, "Ignoring unexpected non-DATA RDPEMT PDU");
                }
                Ok(None) => break,
                Err(err) => {
                    debug!(peer = %peer, error = %err, "RDPEMT read loop ended");
                    break;
                }
            }
        }
    };

    // Pump outgoing DRDYNVC PDUs + subheaders from TCP RdpServer -> UDP, coalescing bursts.
    let write_task = async {
        while let Some(first_packet) = out_rx.recv().await {
            if write_tunnel_pdu(
                &mut tls_write,
                &TunnelPdu::Data {
                    subheaders: first_packet.subheaders,
                    payload: first_packet.payload,
                },
            )
            .await
            .is_err()
            {
                break;
            }
            for _ in 1..MAX_COALESCED_WRITES {
                match out_rx.try_recv() {
                    Ok(next_packet) => {
                        if write_tunnel_pdu(
                            &mut tls_write,
                            &TunnelPdu::Data {
                                subheaders: next_packet.subheaders,
                                payload: next_packet.payload,
                            },
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            if tls_write.flush().await.is_err() {
                break;
            }
        }
        let _ = tls_write.shutdown().await;
    };

    tokio::select! {
        () = read_task => {}
        () = write_task => {}
        changed = shutdown_rx.changed() => {
            let _ = changed;
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::too_many_lines
)]
pub mod tests {
    use ironrdp_server::tokio_rustls::TlsConnector;
    use ironrdp_server::tokio_rustls::rustls::client::danger::{
        HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
    };
    use ironrdp_server::tokio_rustls::rustls::crypto::aws_lc_rs;
    use ironrdp_server::tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use ironrdp_server::tokio_rustls::rustls::{
        ClientConfig, DigitallySignedStruct, SignatureScheme,
    };

    use super::*;
    use crate::rdpeudp::connect_test_client;
    use crate::tls::load_or_generate_tls;

    /// Test-only TLS verifier accepting our locally generated self-signed certificate.
    #[derive(Debug)]
    struct AcceptSelfSignedCert;

    impl ServerCertVerifier for AcceptSelfSignedCert {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> std::result::Result<ServerCertVerified, ironrdp_server::tokio_rustls::rustls::Error>
        {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, ironrdp_server::tokio_rustls::rustls::Error>
        {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, ironrdp_server::tokio_rustls::rustls::Error>
        {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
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
    pub fn make_test_tls_connector() -> TlsConnector {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptSelfSignedCert))
            .with_no_client_auth();
        TlsConnector::from(Arc::new(cfg))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tunnel_pdu_wire_roundtrip_and_autodetect_subheaders() {
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectRequest, AutoDetectResponse, BW_RESULTS_CONTINUOUS, BW_START_RELIABLE_UDP,
            BW_STOP_RELIABLE_UDP,
        };

        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let req = TunnelPdu::CreateRequest {
            request_id: 42,
            reserved: 0,
            security_cookie: [0xAB; 16],
        };
        let rsp = TunnelPdu::CreateResponse {
            hr_response: HRESULT_S_OK,
        };
        let data = TunnelPdu::data(vec![1, 2, 3, 4, 5]);

        let bw_start_sub = encode_vec(&AutoDetectRequest::bw_start_continuous(7)).unwrap();
        let bw_stop_sub = encode_vec(&AutoDetectRequest::bw_stop_continuous(7)).unwrap();
        let data_with_subs = TunnelPdu::Data {
            subheaders: vec![bw_start_sub.clone(), bw_stop_sub.clone()],
            payload: vec![0xAA, 0xBB, 0xCC],
        };

        let bw_results_sub = encode_vec(&AutoDetectResponse::BandwidthMeasureResults {
            sequence_number: 7,
            response_type: BW_RESULTS_CONTINUOUS,
            time_delta_ms: 12,
            byte_count: 120_000,
        })
        .unwrap();
        let subheader_only = TunnelPdu::Data {
            subheaders: vec![bw_results_sub.clone()],
            payload: Vec::new(),
        };

        write_tunnel_pdu(&mut tx, &req).await.unwrap();
        write_tunnel_pdu(&mut tx, &rsp).await.unwrap();
        write_tunnel_pdu(&mut tx, &data).await.unwrap();
        write_tunnel_pdu(&mut tx, &data_with_subs).await.unwrap();
        write_tunnel_pdu(&mut tx, &subheader_only).await.unwrap();
        // Manually inject a DATA PDU with a non-standard 2-byte subheader (`SubHeaderLength=0xFF > 2`).
        let with_unknown_sub = [ACTION_DATA, 3, 0, 6, 0xFF, 0xEE, 9, 8, 7];
        tx.write_all(&with_unknown_sub).await.unwrap();
        tx.shutdown().await.unwrap();

        assert_eq!(read_tunnel_pdu(&mut rx).await.unwrap(), Some(req));
        assert_eq!(read_tunnel_pdu(&mut rx).await.unwrap(), Some(rsp));
        assert_eq!(read_tunnel_pdu(&mut rx).await.unwrap(), Some(data));

        let decoded_subs = read_tunnel_pdu(&mut rx).await.unwrap().unwrap();
        assert_eq!(decoded_subs, data_with_subs);
        if let TunnelPdu::Data { subheaders, .. } = decoded_subs {
            assert!(matches!(
                decode::<AutoDetectRequest>(&subheaders[0]).unwrap(),
                AutoDetectRequest::BandwidthMeasureStart {
                    sequence_number: 7,
                    request_type: BW_START_RELIABLE_UDP,
                }
            ));
            assert!(matches!(
                decode::<AutoDetectRequest>(&subheaders[1]).unwrap(),
                AutoDetectRequest::BandwidthMeasureStop {
                    sequence_number: 7,
                    request_type: BW_STOP_RELIABLE_UDP,
                    payload: None,
                }
            ));
        }

        let decoded_only = read_tunnel_pdu(&mut rx).await.unwrap().unwrap();
        assert_eq!(decoded_only, subheader_only);
        if let TunnelPdu::Data {
            subheaders,
            payload,
        } = decoded_only
        {
            assert_eq!(payload, Vec::<u8>::new());
            assert!(matches!(
                decode::<AutoDetectResponse>(&subheaders[0]).unwrap(),
                AutoDetectResponse::BandwidthMeasureResults {
                    sequence_number: 7,
                    response_type: BW_RESULTS_CONTINUOUS,
                    time_delta_ms: 12,
                    byte_count: 120_000,
                }
            ));
        }

        // Malformed subheader length is gracefully ignored without dropping the DATA payload.
        assert_eq!(
            read_tunnel_pdu(&mut rx).await.unwrap(),
            Some(TunnelPdu::data(vec![9, 8, 7]))
        );
        assert_eq!(read_tunnel_pdu(&mut rx).await.unwrap(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_tls_and_rdpemt_tunnel_authenticates_and_exchanges_dvc_pdus() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(
            load_or_generate_tls(
                &dir.path().join("cert.pem"),
                &dir.path().join("key.pem"),
                true,
            )
            .unwrap(),
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mux = UdpMuxListener::bind("127.0.0.1:0".parse().unwrap(), shutdown_rx.clone())
            .expect("bind loopback UDP mux");
        let addr = mux.local_addr();
        let registry = UdpTransportRegistry::new();

        tokio::spawn(run_rdpemt_listener(
            mux,
            Arc::clone(&identity),
            registry.clone(),
            shutdown_rx,
        ));

        let connector = make_test_tls_connector();

        // 1. Wrong security cookie must be rejected with E_ABORT.
        let bad_udp = connect_test_client(addr, None).await.unwrap();
        let mut bad_tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), bad_udp)
            .await
            .unwrap();
        write_tunnel_pdu(
            &mut bad_tls,
            &TunnelPdu::CreateRequest {
                request_id: 999,
                reserved: 0,
                security_cookie: [0x11; 16],
            },
        )
        .await
        .unwrap();
        bad_tls.flush().await.unwrap();
        let bad_rsp = read_tunnel_pdu(&mut bad_tls).await.unwrap().unwrap();
        assert_eq!(
            bad_rsp,
            TunnelPdu::CreateResponse {
                hr_response: HRESULT_E_ABORT,
            }
        );

        // 2. Valid registered cookie must succeed with S_OK and exchange DVC PDUs over lossy UDP.
        let (pending, tunnel_rx) = registry.register();
        let good_udp = connect_test_client(addr, Some(11)).await.unwrap();
        let mut good_tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), good_udp)
            .await
            .unwrap();
        write_tunnel_pdu(
            &mut good_tls,
            &TunnelPdu::CreateRequest {
                request_id: pending.request_id(),
                reserved: 0,
                security_cookie: pending.security_cookie(),
            },
        )
        .await
        .unwrap();
        good_tls.flush().await.unwrap();

        let good_rsp = read_tunnel_pdu(&mut good_tls).await.unwrap().unwrap();
        assert_eq!(
            good_rsp,
            TunnelPdu::CreateResponse {
                hr_response: HRESULT_S_OK,
            }
        );

        let mut server_tunnel = tokio::time::timeout(Duration::from_secs(3), tunnel_rx)
            .await
            .unwrap()
            .unwrap();

        // Server sends two DVC PDUs -> client receives them intact.
        let pdu_a = vec![0x30u8; 1500];
        let pdu_b = vec![0x31u8; 800];
        server_tunnel
            .tx
            .send(UdpTunnelPacket::data(pdu_a.clone()))
            .unwrap();
        server_tunnel
            .tx
            .send(UdpTunnelPacket::data(pdu_b.clone()))
            .unwrap();

        assert_eq!(
            read_tunnel_pdu(&mut good_tls).await.unwrap(),
            Some(TunnelPdu::data(pdu_a))
        );
        assert_eq!(
            read_tunnel_pdu(&mut good_tls).await.unwrap(),
            Some(TunnelPdu::data(pdu_b))
        );

        // Client sends a DVC PDU -> server receives it via `server_tunnel.rx`.
        let client_pdu = vec![0x99u8; 420];
        write_tunnel_pdu(&mut good_tls, &TunnelPdu::data(client_pdu.clone()))
            .await
            .unwrap();
        good_tls.flush().await.unwrap();

        let got = tokio::time::timeout(Duration::from_secs(3), server_tunnel.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, UdpTunnelPacket::data(client_pdu));

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_udp_tunnel_roundtrips_autodetect_bandwidth_subheaders_for_performance_report()
    {
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectRequest, AutoDetectResponse, BW_RESULTS_CONTINUOUS, BW_START_RELIABLE_UDP,
            BW_STOP_RELIABLE_UDP, NETCHAR_RESULT_ALL,
        };
        use ironrdp_server::autodetect::AutoDetectManager;

        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(
            load_or_generate_tls(
                &dir.path().join("cert.pem"),
                &dir.path().join("key.pem"),
                true,
            )
            .unwrap(),
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mux = UdpMuxListener::bind("127.0.0.1:0".parse().unwrap(), shutdown_rx.clone())
            .expect("bind loopback UDP mux");
        let addr = mux.local_addr();
        let registry = UdpTransportRegistry::new();

        tokio::spawn(run_rdpemt_listener(
            mux,
            Arc::clone(&identity),
            registry.clone(),
            shutdown_rx,
        ));

        let connector = make_test_tls_connector();
        let (pending, tunnel_rx) = registry.register();
        let client_udp = connect_test_client(addr, None).await.unwrap();
        let mut client_tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), client_udp)
            .await
            .unwrap();
        write_tunnel_pdu(
            &mut client_tls,
            &TunnelPdu::CreateRequest {
                request_id: pending.request_id(),
                reserved: 0,
                security_cookie: pending.security_cookie(),
            },
        )
        .await
        .unwrap();
        client_tls.flush().await.unwrap();
        assert_eq!(
            read_tunnel_pdu(&mut client_tls).await.unwrap(),
            Some(TunnelPdu::CreateResponse {
                hr_response: HRESULT_S_OK,
            })
        );

        let mut server_tunnel = tokio::time::timeout(Duration::from_secs(3), tunnel_rx)
            .await
            .unwrap()
            .unwrap();

        // Seed RTT and allocate a continuous bandwidth burst pair (BW_START / BW_STOP).
        let mut mgr = AutoDetectManager::new();
        let rtt_req = mgr.send_rtt_request();
        let _ = mgr.handle_response(&AutoDetectResponse::RttResponse {
            sequence_number: rtt_req.sequence_number(),
        });
        let (bw_start, bw_stop) = mgr.next_bandwidth_burst().unwrap();
        let bw_seq = bw_start.sequence_number();
        let start_sub = encode_vec(&bw_start).unwrap();
        let stop_sub = encode_vec(&bw_stop).unwrap();

        // Server sends a >= 64 KiB burst (48 x 1500 = 72_000 bytes) bracketed over UDP subheaders.
        for idx in 0usize..48 {
            let mut subheaders = Vec::new();
            if idx == 0 {
                subheaders.push(start_sub.clone());
            } else if idx == 47 {
                subheaders.push(stop_sub.clone());
            }
            server_tunnel
                .tx
                .send(UdpTunnelPacket {
                    subheaders,
                    payload: vec![u8::try_from(idx).unwrap(); 1500],
                })
                .unwrap();
        }

        // Client receives the burst, observes BW_START on packet 0 and BW_STOP on packet 47,
        // and tallies the bytes received between them.
        let mut counting = false;
        let mut counted_bytes: u32 = 0;
        let mut stopped = false;
        for idx in 0usize..48 {
            let pdu =
                tokio::time::timeout(Duration::from_secs(5), read_tunnel_pdu(&mut client_tls))
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            let TunnelPdu::Data {
                subheaders,
                payload,
            } = pdu
            else {
                panic!("expected TunnelPdu::Data");
            };
            assert_eq!(payload.len(), 1500);
            for sub in &subheaders {
                match decode::<AutoDetectRequest>(sub).unwrap() {
                    AutoDetectRequest::BandwidthMeasureStart {
                        sequence_number,
                        request_type: BW_START_RELIABLE_UDP,
                    } => {
                        assert_eq!(idx, 0);
                        assert_eq!(sequence_number, bw_seq);
                        counting = true;
                        counted_bytes = 0;
                    }
                    AutoDetectRequest::BandwidthMeasureStop {
                        sequence_number,
                        request_type: BW_STOP_RELIABLE_UDP,
                        payload: None,
                    } => {
                        assert_eq!(idx, 47);
                        assert_eq!(sequence_number, bw_seq);
                        stopped = true;
                    }
                    other => panic!("unexpected subheader request: {other:?}"),
                }
            }
            if counting && !stopped {
                counted_bytes = counted_bytes.saturating_add(u32::try_from(payload.len()).unwrap());
            }
        }
        assert!(stopped);
        assert!(counted_bytes >= 64 * 1024);

        // Client replies with a PayloadLength=0 RDP_TUNNEL_DATA carrying BandwidthMeasureResults.
        let bw_rsp_sub = encode_vec(&AutoDetectResponse::BandwidthMeasureResults {
            sequence_number: bw_seq,
            response_type: BW_RESULTS_CONTINUOUS,
            time_delta_ms: 8,
            byte_count: counted_bytes,
        })
        .unwrap();
        write_tunnel_pdu(
            &mut client_tls,
            &TunnelPdu::Data {
                subheaders: vec![bw_rsp_sub],
                payload: Vec::new(),
            },
        )
        .await
        .unwrap();
        client_tls.flush().await.unwrap();

        let incoming = tokio::time::timeout(Duration::from_secs(3), server_tunnel.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(incoming.payload, Vec::<u8>::new());
        assert_eq!(incoming.subheaders.len(), 1);
        let decoded_rsp: AutoDetectResponse = decode(&incoming.subheaders[0]).unwrap();
        let _ = mgr.handle_response(&decoded_rsp);

        let expected_kbps = u32::try_from(u64::from(counted_bytes).saturating_mul(8) / 8).unwrap();
        assert_eq!(mgr.bandwidth_kbps(), Some(expected_kbps));
        assert!(matches!(
            mgr.build_netchar_result().unwrap(),
            AutoDetectRequest::NetworkCharacteristicsResult {
                request_type: NETCHAR_RESULT_ALL,
                base_rtt_ms: Some(_),
                bandwidth_kbps: Some(bw),
                ..
            } if bw == expected_kbps
        ));

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn drdynvc_v3_soft_sync_request_and_response_roundtrip() {
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_dvc::pdu::{
            CapabilitiesResponsePdu, CapsVersion, DrdynvcClientPdu, DrdynvcServerPdu,
            SoftSyncResponsePdu, TUNNELTYPE_UDPFECR,
        };
        use ironrdp_dvc::{DrdynvcServer, DvcMessage, DvcProcessor, DvcServerProcessor};
        use ironrdp_pdu::PduResult;
        use ironrdp_svc::SvcProcessor as _;

        struct DummyDvc;
        ironrdp_core::impl_as_any!(DummyDvc);
        impl DvcProcessor for DummyDvc {
            fn channel_name(&self) -> &'static str {
                "Test::Dummy"
            }
            fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
                Ok(Vec::new())
            }
            fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
                Ok(Vec::new())
            }
        }
        impl DvcServerProcessor for DummyDvc {}

        let mut dvc = DrdynvcServer::new()
            .with_caps_version(CapsVersion::V3)
            .with_dynamic_channel(DummyDvc);

        // Start advertises DYNVC_CAPS_VERSION3.
        let start_msgs = dvc.start().unwrap();
        assert_eq!(start_msgs.len(), 1);
        let caps_bytes = start_msgs[0].encode_unframed_pdu().unwrap();
        let caps_pdu: DrdynvcServerPdu = decode(&caps_bytes).unwrap();
        assert!(matches!(
            caps_pdu,
            DrdynvcServerPdu::Capabilities(ref c) if c.version() == CapsVersion::V3
        ));

        // Client replies with Caps V3 -> server issues CreateRequest.
        let client_caps = encode_vec(&DrdynvcClientPdu::Capabilities(
            CapabilitiesResponsePdu::new(CapsVersion::V3),
        ))
        .unwrap();
        let create_msgs = dvc.process(&client_caps).unwrap();
        assert_eq!(create_msgs.len(), 1);
        assert_eq!(dvc.client_caps_version(), Some(CapsVersion::V3));
        assert!(!dvc.all_channels_settled());

        // Client accepts channel 0 -> channels are settled.
        let create_rsp = [0x10, 0x00, 0x00, 0x00, 0x00, 0x00];
        let _ = dvc.process(&create_rsp).unwrap();
        assert!(dvc.all_channels_settled());
        assert_eq!(dvc.opened_channel_ids(), vec![0]);

        // Server builds Soft-Sync Request for UDP_FECR.
        let soft_sync_msg = dvc.build_soft_sync_request(TUNNELTYPE_UDPFECR).unwrap();
        let soft_sync_raw = soft_sync_msg.encode_unframed_pdu().unwrap();
        // Per [MS-RDPEDYC] 2.2.5.1, Length excludes the 1-byte header and 1-byte Pad.
        let encoded_len = u32::from_le_bytes([
            soft_sync_raw[2],
            soft_sync_raw[3],
            soft_sync_raw[4],
            soft_sync_raw[5],
        ]);
        assert_eq!(
            usize::try_from(encoded_len).unwrap(),
            soft_sync_raw.len().saturating_sub(2)
        );
        let decoded_req: DrdynvcServerPdu = decode(&soft_sync_raw).unwrap();
        match decoded_req {
            DrdynvcServerPdu::SoftSyncRequest(req) => {
                assert_eq!(req.channel_lists.len(), 1);
                assert_eq!(req.channel_lists[0].tunnel_type, TUNNELTYPE_UDPFECR);
                assert_eq!(req.channel_lists[0].channel_ids, vec![0]);
            }
            other => assert_eq!(format!("{other:?}"), "SoftSyncRequest"),
        }

        // Client confirms Soft-Sync Response for UDP_FECR.
        let soft_sync_rsp = encode_vec(&DrdynvcClientPdu::SoftSyncResponse(
            SoftSyncResponsePdu::new(vec![TUNNELTYPE_UDPFECR]),
        ))
        .unwrap();
        let _ = dvc.process(&soft_sync_rsp).unwrap();
        assert_eq!(dvc.soft_sync_confirmed_tunnels(), &[TUNNELTYPE_UDPFECR]);
    }
}
