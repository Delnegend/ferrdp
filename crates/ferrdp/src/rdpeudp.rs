// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Reliable `MS-RDPEUDP` v1 (`UDP_FECR`) datagram transport.
//!
//! Implements the big-endian `MS-RDPEUDP` v1 framing, 3-way `SYN`/`SYN+ACK`/`ACK`
//! handshake, RLE-encoded `AckVector` selective acknowledgements, fast retransmit,
//! RTO retransmission, and out-of-order reassembly, presenting each accepted peer as
//! a standard `AsyncRead + AsyncWrite` byte stream for `TLS` and `MS-RDPEMT`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::Read as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, trace, warn};

/// Fixed size of `RDPUDP_FEC_HEADER` in bytes.
pub const FEC_HEADER_LEN: usize = 8;
/// Fixed size of `RDPUDP_SYNDATA_PAYLOAD` in bytes.
pub const SYN_DATA_LEN: usize = 8;
/// Fixed size of `RDPUDP_CORRELATION_ID_PAYLOAD` in bytes (16-byte ID + 16-byte reserved).
pub const CORRELATION_ID_LEN: usize = 32;
/// Fixed size of `RDPUDP_SYNDATAEX_PAYLOAD` in bytes.
pub const SYN_DATA_EX_LEN: usize = 4;
/// Fixed size of `RDPUDP_ACK_OF_ACKVECTOR_HEADER` in bytes.
pub const AOA_HEADER_LEN: usize = 4;
/// Fixed size of `RDPUDP_SOURCE_PAYLOAD_HEADER` in bytes.
pub const SOURCE_PAYLOAD_HEADER_LEN: usize = 8;

/// Maximum permitted `uAckVectorSize` per `MS-RDPEUDP` 2.2.2.7.
pub const MAX_ACK_VECTOR_BYTES: usize = 2048;
/// Maximum number of packets represented by a single RLE byte (`0..=63` -> `1..=64`).
const MAX_RLE_RUN: usize = 64;

/// Minimum `MS-RDPEUDP` v1 MTU per specification.
pub const MIN_MTU: u16 = 1132;
/// Default and maximum `MS-RDPEUDP` v1 MTU per specification.
pub const MAX_MTU: u16 = 1232;
/// Overhead reserved for `RDPUDP_FEC_HEADER` + `RDPUDP_ACK_VECTOR_HEADER` + `AOA` +
/// `RDPUDP_SOURCE_PAYLOAD_HEADER` so `DATA` packets never exceed the negotiated MTU.
const DATA_PACKET_OVERHEAD: usize = 64;
/// Interval (in newly cumulatively acknowledged packets) between `RDPUDP_FLAG_ACK_OF_ACKS` updates
/// per `MS-RDPEUDP` 2.2.2.6.
const AOA_PACKET_INTERVAL: i32 = 20;

/// Initial `RDPUDP_SYNDATAEX_PAYLOAD` version info flag (`RDPUDP_VERSION_INFO_VALID`).
pub const RDPUDP_VERSION_INFO_VALID: u16 = 0x0001;
/// `MS-RDPEUDP` protocol version 1 (`RDPUDP_PROTOCOL_VERSION_1`).
pub const RDPUDP_PROTOCOL_VERSION_1: u16 = 0x0001;

/// `RDPUDP_FEC_HEADER` flag: initialize a new connection (`RDPUDP_FLAG_SYN`).
pub const FLAG_SYN: u16 = 0x0001;
/// `RDPUDP_FEC_HEADER` flag: terminate the connection (`RDPUDP_FLAG_FIN`).
pub const FLAG_FIN: u16 = 0x0002;
/// `RDPUDP_FEC_HEADER` flag: carries `snSourceAck` and `RDPUDP_ACK_VECTOR_HEADER` (`RDPUDP_FLAG_ACK`).
pub const FLAG_ACK: u16 = 0x0004;
/// `RDPUDP_FEC_HEADER` flag: carries a payload (`RDPUDP_FLAG_DATA`).
pub const FLAG_DATA: u16 = 0x0008;
/// `RDPUDP_FEC_HEADER` flag: payload is FEC parity data (`RDPUDP_FLAG_FEC`).
pub const FLAG_FEC: u16 = 0x0010;
/// `RDPUDP_FEC_HEADER` flag: congestion notification (`RDPUDP_FLAG_CN`).
pub const FLAG_CN: u16 = 0x0020;
/// `RDPUDP_FEC_HEADER` flag: congestion window reduced (`RDPUDP_FLAG_CWR`).
pub const FLAG_CWR: u16 = 0x0040;
/// `RDPUDP_FEC_HEADER` flag: Ack-of-AckVector header follows (`RDPUDP_FLAG_ACK_OF_ACKS`).
pub const FLAG_AOA: u16 = 0x0100;
/// `RDPUDP_FEC_HEADER` flag: lossy mode requested (`RDPUDP_FLAG_SYNLOSSY`).
pub const FLAG_SYNLOSSY: u16 = 0x0200;
/// `RDPUDP_FEC_HEADER` flag: acknowledgement was delayed (`RDPUDP_FLAG_ACKDELAYED`).
pub const FLAG_ACKDELAYED: u16 = 0x0400;
/// `RDPUDP_FEC_HEADER` flag: 32-byte correlation ID follows `SYN` (`RDPUDP_FLAG_CORRELATION_ID`).
pub const FLAG_CORRELATION_ID: u16 = 0x0800;
/// `RDPUDP_FEC_HEADER` flag: `RDPUDP_SYNDATAEX_PAYLOAD` follows (`RDPUDP_FLAG_SYNEX`).
pub const FLAG_SYNEX: u16 = 0x1000;

/// `AckVector` state: datagram received (`DATAGRAM_RECEIVED`).
pub const ACK_STATE_RECEIVED: u8 = 0;
/// `AckVector` state: datagram not yet received (`DATAGRAM_NOT_YET_RECEIVED`).
pub const ACK_STATE_NOT_YET_RECEIVED: u8 = 3;

/// Default advertised receive window (in datagrams).
const DEFAULT_RECV_WINDOW: u16 = 256;
/// Maximum in-flight send window (in datagrams).
const MAX_SEND_WINDOW: u16 = 256;
/// Maximum concurrent peer UDP sessions tracked by a single listener.
const MAX_CONCURRENT_SESSIONS: usize = 64;
/// Per-peer incoming datagram channel capacity.
const PEER_RX_QUEUE_CAPACITY: usize = 512;
/// Duplex byte buffer size bridging `RdpeudpSession` and `tokio-rustls`.
const DUPLEX_BUF_BYTES: usize = 256 * 1024;
/// Maximum queued bytes waiting to drain into the TLS stream before closing receive window.
const MAX_PENDING_APP_BYTES: usize = 256 * 1024;
/// Kernel UDP receive/send buffer target size (2 MiB) for bursty video frames.
const UDP_SOCKET_BUF_BYTES: usize = 2 * 1024 * 1024;
/// Maximum UDP datagram receive buffer size.
const MAX_UDP_DATAGRAM_BYTES: usize = 2048;

/// Interval for retransmitting `SYN+ACK` during the 3-way handshake.
const HANDSHAKE_RETRANSMIT_INTERVAL: Duration = Duration::from_millis(250);
/// Overall timeout for completing the 3-way UDP handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Periodic driver tick interval for delayed ACKs and retransmission checks.
const DRIVER_TICK_INTERVAL: Duration = Duration::from_millis(10);
/// Idle timeout closing a silent peer connection.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Linger duration after local write EOF (once unacked data drains) while peer is quiet.
const LOCAL_EOF_LINGER: Duration = Duration::from_millis(500);
/// Initial retransmission timeout (RTO) before RTT samples arrive.
const INITIAL_RTO_MS: u64 = 120;
/// Minimum retransmission timeout (RTO).
const MIN_RTO_MS: u64 = 40;
/// Maximum retransmission timeout (RTO).
const MAX_RTO_MS: u64 = 1000;
/// Number of in-order received data packets before flushing an immediate ACK.
const ACK_BATCH_THRESHOLD: u16 = 4;
/// Maximum packets retransmitted on a single 10 ms timer tick.
const MAX_RETRANSMIT_BURST: usize = 12;
/// Minimum number of higher `SACKed` packets required to trigger fast retransmit.
const FAST_RETRANSMIT_SACK_THRESHOLD: usize = 2;

/// Big-endian 8-byte `RDPUDP_FEC_HEADER` (`MS-RDPEUDP` 2.2.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecHeader {
    /// Highest contiguous source sequence number received from the peer.
    pub sn_source_ack: u32,
    /// Sender's current receive window in packets.
    pub receive_window_size: u16,
    /// Bitmask of `FLAG_*` control flags.
    pub flags: u16,
}

/// Big-endian 8-byte `RDPUDP_SYNDATA_PAYLOAD` (`MS-RDPEUDP` 2.2.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynData {
    /// Initial sequence number chosen by the sender of the `SYN`.
    pub initial_seq_num: u32,
    /// Client-to-server MTU in bytes.
    pub upstream_mtu: u16,
    /// Server-to-client MTU in bytes.
    pub downstream_mtu: u16,
}

/// Big-endian 4-byte `RDPUDP_SYNDATAEX_PAYLOAD` (`MS-RDPEUDP` 2.2.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynDataEx {
    /// Extension flags (`RDPUDP_VERSION_INFO_VALID`).
    pub flags: u16,
    /// Protocol version (`RDPUDP_PROTOCOL_VERSION_1`).
    pub udp_version: u16,
}

/// Big-endian 8-byte `RDPUDP_SOURCE_PAYLOAD_HEADER` (`MS-RDPEUDP` 2.2.2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePayloadHeader {
    /// Coded sequence number (equals `sn_source_start` for non-FEC source packets).
    pub sn_coded: u32,
    /// Source sequence number of this packet.
    pub sn_source_start: u32,
}

/// Single RLE entry inside `RDPUDP_ACK_VECTOR_HEADER` (`MS-RDPEUDP` 2.2.2.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckVectorEntry {
    /// Two-bit packet state (`ACK_STATE_RECEIVED` or `ACK_STATE_NOT_YET_RECEIVED`).
    pub state: u8,
    /// Number of consecutive packets (`1..=64`).
    pub count: u8,
}

impl AckVectorEntry {
    /// Encodes this RLE entry into a single wire byte.
    #[must_use]
    pub const fn to_wire_byte(self) -> u8 {
        let len_bits = self.count.saturating_sub(1) & 0x3F;
        ((self.state & 0x03) << 6) | len_bits
    }

    /// Decodes a single wire byte into an RLE entry.
    #[must_use]
    pub const fn from_wire_byte(byte: u8) -> Self {
        Self {
            state: (byte >> 6) & 0x03,
            count: (byte & 0x3F).saturating_add(1),
        }
    }
}

/// Decoded `MS-RDPEUDP` v1 datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdpeudpPacket {
    /// Mandatory 8-byte FEC header.
    pub header: FecHeader,
    /// Present when `FLAG_SYN` is set.
    pub syn_data: Option<SynData>,
    /// Optional 16-byte correlation ID when `FLAG_CORRELATION_ID` is set.
    pub correlation_id: Option<[u8; 16]>,
    /// Optional protocol version extension when `FLAG_SYNEX` is set.
    pub syn_ex: Option<SynDataEx>,
    /// Present when `FLAG_ACK` is set and `FLAG_SYN` is not set.
    pub ack_vector: Option<Vec<AckVectorEntry>>,
    /// Present when `FLAG_AOA` is set.
    pub ack_of_acks: Option<u32>,
    /// Present when `FLAG_DATA` is set and `FLAG_FEC` is not set.
    pub source_header: Option<SourcePayloadHeader>,
    /// Raw application payload bytes when `source_header` is `Some`.
    pub payload: Bytes,
}

impl RdpeudpPacket {
    /// Decodes a single `MS-RDPEUDP` v1 datagram from raw UDP bytes.
    pub fn decode(raw: Bytes) -> Result<Self> {
        let mut buf = raw;
        if buf.len() < FEC_HEADER_LEN {
            bail!(
                "RDPEUDP packet too short for FEC header ({} bytes)",
                buf.len()
            );
        }
        let sn_source_ack = buf.get_u32();
        let receive_window_size = buf.get_u16();
        let flags = buf.get_u16();
        let header = FecHeader {
            sn_source_ack,
            receive_window_size,
            flags,
        };

        let is_syn = (flags & FLAG_SYN) != 0;
        let is_ack = (flags & FLAG_ACK) != 0;
        let is_data = (flags & FLAG_DATA) != 0;
        let is_fec = (flags & FLAG_FEC) != 0;
        let has_corr = (flags & FLAG_CORRELATION_ID) != 0;
        let has_synex = (flags & FLAG_SYNEX) != 0;
        let has_aoa = (flags & FLAG_AOA) != 0;

        let syn_data = if is_syn {
            if buf.len() < SYN_DATA_LEN {
                bail!("RDPEUDP SYN packet truncated before SynData");
            }
            Some(SynData {
                initial_seq_num: buf.get_u32(),
                upstream_mtu: buf.get_u16(),
                downstream_mtu: buf.get_u16(),
            })
        } else {
            None
        };

        let correlation_id = if has_corr {
            if buf.len() < CORRELATION_ID_LEN {
                bail!("RDPEUDP packet truncated before CorrelationId");
            }
            let mut id = [0u8; 16];
            buf.copy_to_slice(&mut id);
            buf.advance(16); // reserved bytes
            Some(id)
        } else {
            None
        };

        let syn_ex = if has_synex {
            if buf.len() < SYN_DATA_EX_LEN {
                bail!("RDPEUDP packet truncated before SynDataEx");
            }
            Some(SynDataEx {
                flags: buf.get_u16(),
                udp_version: buf.get_u16(),
            })
        } else {
            None
        };

        let ack_vector = if is_ack && !is_syn {
            if buf.is_empty() && !has_aoa && !is_data {
                // MS-RDPEUDP 3-way handshake ACK may omit RDPUDP_ACK_VECTOR_HEADER (8-byte packet).
                None
            } else {
                Some(decode_ack_vector(&mut buf, has_aoa || is_data)?)
            }
        } else {
            None
        };

        let ack_of_acks = if has_aoa {
            if buf.len() < AOA_HEADER_LEN {
                bail!("RDPEUDP packet truncated before AOA header");
            }
            Some(buf.get_u32())
        } else {
            None
        };

        let (source_header, payload) = if is_data && !is_fec {
            if buf.len() < SOURCE_PAYLOAD_HEADER_LEN {
                bail!("RDPEUDP DATA packet truncated before SourcePayloadHeader");
            }
            let sn_coded = buf.get_u32();
            let sn_source_start = buf.get_u32();
            (
                Some(SourcePayloadHeader {
                    sn_coded,
                    sn_source_start,
                }),
                buf,
            )
        } else {
            // Trailing padding on SYN (MTU probe) or FEC parity payloads are safely ignored.
            (None, Bytes::new())
        };

        Ok(Self {
            header,
            syn_data,
            correlation_id,
            syn_ex,
            ack_vector,
            ack_of_acks,
            source_header,
            payload,
        })
    }

    /// Encodes this packet into big-endian `MS-RDPEUDP` v1 wire bytes.
    pub fn encode(&self) -> Result<Bytes> {
        let ack_bytes_len = self.ack_vector.as_ref().map_or(0, Vec::len);
        if ack_bytes_len > MAX_ACK_VECTOR_BYTES {
            bail!("RDPEUDP AckVector length {ack_bytes_len} exceeds {MAX_ACK_VECTOR_BYTES}");
        }
        let ack_pad = if self.ack_vector.is_some() {
            ack_vector_padding(ack_bytes_len)
        } else {
            0
        };

        let capacity = FEC_HEADER_LEN
            .saturating_add(if self.syn_data.is_some() {
                SYN_DATA_LEN
            } else {
                0
            })
            .saturating_add(if self.correlation_id.is_some() {
                CORRELATION_ID_LEN
            } else {
                0
            })
            .saturating_add(if self.syn_ex.is_some() {
                SYN_DATA_EX_LEN
            } else {
                0
            })
            .saturating_add(if self.ack_vector.is_some() {
                2usize.saturating_add(ack_bytes_len).saturating_add(ack_pad)
            } else {
                0
            })
            .saturating_add(if self.ack_of_acks.is_some() {
                AOA_HEADER_LEN
            } else {
                0
            })
            .saturating_add(if self.source_header.is_some() {
                SOURCE_PAYLOAD_HEADER_LEN.saturating_add(self.payload.len())
            } else {
                0
            });

        let mut out = BytesMut::with_capacity(capacity);
        out.put_u32(self.header.sn_source_ack);
        out.put_u16(self.header.receive_window_size);
        out.put_u16(self.header.flags);

        if let Some(syn) = self.syn_data {
            out.put_u32(syn.initial_seq_num);
            out.put_u16(syn.upstream_mtu);
            out.put_u16(syn.downstream_mtu);
        }

        if let Some(corr) = self.correlation_id {
            out.put_slice(&corr);
            out.put_slice(&[0u8; 16]);
        }

        if let Some(ex) = self.syn_ex {
            out.put_u16(ex.flags);
            out.put_u16(ex.udp_version);
        }

        if let Some(ref entries) = self.ack_vector {
            let size_u16 =
                u16::try_from(entries.len()).context("AckVector length exceeds u16::MAX")?;
            out.put_u16(size_u16);
            for entry in entries {
                out.put_u8(entry.to_wire_byte());
            }
            for _ in 0..ack_pad {
                out.put_u8(0);
            }
        }

        if let Some(aoa) = self.ack_of_acks {
            out.put_u32(aoa);
        }

        if let Some(src) = self.source_header {
            out.put_u32(src.sn_coded);
            out.put_u32(src.sn_source_start);
            out.put_slice(&self.payload);
        }

        Ok(out.freeze())
    }
}

/// Decodes `RDPUDP_ACK_VECTOR_HEADER` and consumes its trailing 4-byte alignment padding.
fn decode_ack_vector(buf: &mut Bytes, has_trailing_headers: bool) -> Result<Vec<AckVectorEntry>> {
    if buf.len() < 2 {
        bail!("RDPEUDP ACK packet truncated before uAckVectorSize");
    }
    let vec_size = usize::from(buf.get_u16());
    if vec_size > MAX_ACK_VECTOR_BYTES {
        bail!("RDPEUDP uAckVectorSize {vec_size} exceeds maximum {MAX_ACK_VECTOR_BYTES}");
    }
    if buf.len() < vec_size {
        bail!("RDPEUDP ACK packet truncated inside AckVector");
    }
    let mut entries = Vec::with_capacity(vec_size);
    for _ in 0..vec_size {
        entries.push(AckVectorEntry::from_wire_byte(buf.get_u8()));
    }
    let padding = ack_vector_padding(vec_size);
    if buf.len() >= padding {
        buf.advance(padding);
    } else if has_trailing_headers {
        bail!("RDPEUDP ACK packet truncated inside AckVector DWORD padding");
    } else {
        buf.clear();
    }
    Ok(entries)
}

/// Returns the number of zero padding bytes (`0..=3`) needed after `uAckVectorSize` (2 bytes)
/// and `vec_len` bytes of `AckVector` so the header finishes on a 4-byte DWORD boundary.
#[must_use]
const fn ack_vector_padding(vec_len: usize) -> usize {
    let rem = vec_len.wrapping_add(2) % 4;
    if rem == 0 {
        0
    } else {
        4usize.wrapping_sub(rem)
    }
}

/// Signed RFC 1982 mod-`2^32` difference `a - b` without `as` casts.
#[must_use]
const fn sn_diff(a: u32, b: u32) -> i32 {
    i32::from_be_bytes(a.wrapping_sub(b).to_be_bytes())
}

/// Returns `true` when `a <= b` in mod-`2^32` sequence number order.
#[must_use]
const fn sn_le(a: u32, b: u32) -> bool {
    sn_diff(a, b) <= 0
}

/// Reads cryptographically random bytes from `/dev/urandom`, falling back to a time/address mix.
pub fn fill_random_bytes(dest: &mut [u8]) {
    if let Ok(mut file) = File::open("/dev/urandom")
        && file.read_exact(dest).is_ok()
    {
        return;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let seed_bytes = nanos.to_le_bytes();
    for (idx, slot) in dest.iter_mut().enumerate() {
        let seed_idx = idx & 0x0F;
        let seed_val = seed_bytes.get(seed_idx).copied().unwrap_or(0xA5);
        let idx_byte = u8::try_from(idx & 0xFF).unwrap_or(0);
        *slot = seed_val ^ idx_byte.wrapping_mul(0x5D);
    }
}

/// Generates a random 32-bit initial sequence number for `MS-RDPEUDP`.
fn random_isn() -> u32 {
    let mut bytes = [0u8; 4];
    fill_random_bytes(&mut bytes);
    u32::from_be_bytes(bytes)
}

/// Appends `remaining` consecutive packets with `state` into RLE `AckVector` entries.
fn push_ack_vector_run(entries: &mut Vec<AckVectorEntry>, state: u8, mut remaining: u64) {
    let max_run = u64::try_from(MAX_RLE_RUN).unwrap_or(64);
    while remaining > 0 && entries.len() < MAX_ACK_VECTOR_BYTES {
        if let Some(last) = entries.last_mut()
            && last.state == state
            && usize::from(last.count) < MAX_RLE_RUN
        {
            let room =
                u64::try_from(MAX_RLE_RUN.saturating_sub(usize::from(last.count))).unwrap_or(0);
            let add = remaining.min(room);
            let add_u8 = u8::try_from(add).unwrap_or(0);
            last.count = last.count.saturating_add(add_u8);
            remaining = remaining.saturating_sub(add);
            continue;
        }
        let chunk = remaining.min(max_run);
        entries.push(AckVectorEntry {
            state,
            count: u8::try_from(chunk).unwrap_or(64),
        });
        remaining = remaining.saturating_sub(chunk);
    }
}

/// Builds a descending RLE `AckVector` (`MS-RDPEUDP` 2.2.2.7 / 2.2.2.6) covering all source
/// sequence numbers from `recv_highest_u64` (`snSourceAck`) down to `recv_aoa_u64 + 1`.
fn build_ack_vector(
    recv_next_u64: u64,
    recv_highest_u64: u64,
    recv_aoa_u64: u64,
    reorder_buf: &BTreeMap<u64, Bytes>,
) -> Vec<AckVectorEntry> {
    let floor = recv_aoa_u64.saturating_add(1);
    if recv_highest_u64 == 0 || recv_highest_u64 < floor {
        return Vec::new();
    }

    let mut entries: Vec<AckVectorEntry> = Vec::new();

    // First encode the out-of-order frontier descending from `recv_highest_u64` down to `recv_next_u64`.
    if recv_highest_u64 >= recv_next_u64 {
        let low = recv_next_u64.max(floor);
        let mut seq = recv_highest_u64;
        loop {
            let state = if reorder_buf.contains_key(&seq) {
                ACK_STATE_RECEIVED
            } else {
                ACK_STATE_NOT_YET_RECEIVED
            };
            push_ack_vector_run(&mut entries, state, 1);
            if entries.len() >= MAX_ACK_VECTOR_BYTES || seq == low {
                break;
            }
            seq = seq.saturating_sub(1);
        }
    }

    // Then encode the contiguous already-delivered range `[floor..=contiguous_high]` in O(run / 64).
    let contiguous_high = recv_highest_u64.min(recv_next_u64.saturating_sub(1));
    if contiguous_high >= floor && entries.len() < MAX_ACK_VECTOR_BYTES {
        let run_len = contiguous_high.saturating_sub(floor).saturating_add(1);
        push_ack_vector_run(&mut entries, ACK_STATE_RECEIVED, run_len);
    }

    entries
}

/// Single unacknowledged source packet tracked for RTO and fast retransmission.
struct SentPacket {
    /// 32-bit `MS-RDPEUDP` sequence number.
    sn: u32,
    /// Raw payload bytes (kept for retransmission).
    payload: Bytes,
    /// Timestamp of initial transmission (for RTT measurement).
    first_tx: Instant,
    /// Timestamp of most recent transmission.
    last_tx: Instant,
    /// Number of retransmissions sent so far.
    retransmits: u32,
    /// Whether the peer has selectively acknowledged this packet via `AckVector`.
    acked_by_vector: bool,
}

/// Established reliable `MS-RDPEUDP` v1 byte stream for a single peer.
pub type RdpeudpStream = DuplexStream;

/// Shared UDP listener that demultiplexes incoming datagrams across concurrent `MS-RDPEUDP` peers.
pub struct UdpMuxListener {
    /// Local bound UDP address.
    local_addr: SocketAddr,
    /// Receiver yielding completed `(peer_addr, stream)` connections after the 3-way handshake.
    accepted_rx: mpsc::Receiver<(SocketAddr, RdpeudpStream)>,
}

impl UdpMuxListener {
    /// Binds a `SO_REUSEADDR` UDP socket on `addr` and spawns its demultiplexer loop.
    pub fn bind(addr: SocketAddr, shutdown_rx: watch::Receiver<bool>) -> Result<Self> {
        let domain = match addr {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        };
        let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
            .context("creating UDP socket for RDPEUDP")?;
        socket
            .set_reuse_address(true)
            .context("setting SO_REUSEADDR on UDP socket")?;
        socket
            .set_nonblocking(true)
            .context("setting non-blocking mode on UDP socket")?;
        // Larger socket buffers prevent bursty 60 FPS video frames from dropping in the kernel.
        let _ = socket.set_recv_buffer_size(UDP_SOCKET_BUF_BYTES);
        let _ = socket.set_send_buffer_size(UDP_SOCKET_BUF_BYTES);
        socket
            .bind(&addr.into())
            .with_context(|| format!("binding RDPEUDP listener on {addr}"))?;

        let std_sock: std::net::UdpSocket = socket.into();
        let local_addr = std_sock
            .local_addr()
            .context("reading bound RDPEUDP local address")?;
        let udp_socket =
            Arc::new(UdpSocket::from_std(std_sock).context("wrapping RDPEUDP socket in Tokio")?);

        let (accepted_tx, accepted_rx) = mpsc::channel(32);
        tokio::spawn(run_udp_mux(udp_socket, accepted_tx, shutdown_rx));

        Ok(Self {
            local_addr,
            accepted_rx,
        })
    }

    /// Returns the actual local address the UDP listener is bound to.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Accepts the next `MS-RDPEUDP` peer whose 3-way handshake has completed.
    pub async fn accept(&mut self) -> Option<(SocketAddr, RdpeudpStream)> {
        self.accepted_rx.recv().await
    }
}

/// Reads all incoming UDP datagrams on `socket` and dispatches them by peer `SocketAddr`.
async fn run_udp_mux(
    socket: Arc<UdpSocket>,
    accepted_tx: mpsc::Sender<(SocketAddr, RdpeudpStream)>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut sessions: HashMap<SocketAddr, mpsc::Sender<Bytes>> = HashMap::new();
    let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];

    loop {
        let recv_res = tokio::select! {
            res = socket.recv_from(&mut buf) => res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        let (len, peer) = match recv_res {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "RDPEUDP recv_from error");
                continue;
            }
        };

        let Some(slice) = buf.get(..len) else {
            continue;
        };
        let dgram = Bytes::copy_from_slice(slice);

        if let Some(tx) = sessions.get(&peer) {
            match tx.try_send(dgram.clone()) {
                Ok(()) => continue,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Drop datagram under extreme backpressure; ARQ will retransmit cleanly.
                    trace!(peer = %peer, "RDPEUDP peer queue full, dropping datagram");
                    continue;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    sessions.remove(&peer);
                }
            }
        }

        // Prune finished sessions before considering a new SYN.
        sessions.retain(|_, tx| !tx.is_closed());
        if sessions.len() >= MAX_CONCURRENT_SESSIONS {
            warn!(
                peer = %peer,
                limit = MAX_CONCURRENT_SESSIONS,
                "RDPEUDP concurrent session limit reached"
            );
            continue;
        }

        let syn_raw_len = dgram.len();
        let Ok(pkt) = RdpeudpPacket::decode(dgram) else {
            continue;
        };
        let is_reliable_syn = (pkt.header.flags & FLAG_SYN) != 0
            && (pkt.header.flags & FLAG_ACK) == 0
            && (pkt.header.flags & FLAG_SYNLOSSY) == 0
            && pkt.syn_data.is_some();

        if !is_reliable_syn {
            continue;
        }

        let (peer_tx, peer_rx) = mpsc::channel(PEER_RX_QUEUE_CAPACITY);
        sessions.insert(peer, peer_tx);
        let sock_clone = Arc::clone(&socket);
        let accept_clone = accepted_tx.clone();
        let peer_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            run_server_session(
                sock_clone,
                peer,
                pkt,
                syn_raw_len,
                peer_rx,
                accept_clone,
                peer_shutdown,
            )
            .await;
        });
    }
}

/// Runs the server-side `MS-RDPEUDP` v1 handshake and reliable transfer loop for one peer.
#[allow(clippy::too_many_lines)]
async fn run_server_session(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    syn_pkt: RdpeudpPacket,
    syn_raw_len: usize,
    mut rx_from_mux: mpsc::Receiver<Bytes>,
    accepted_tx: mpsc::Sender<(SocketAddr, RdpeudpStream)>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let Some(client_syn) = syn_pkt.syn_data else {
        return;
    };

    let client_isn = client_syn.initial_seq_num;
    let server_isn = random_isn();
    let negotiated_up_mtu = client_syn.upstream_mtu.clamp(MIN_MTU, MAX_MTU);
    let negotiated_down_mtu = client_syn.downstream_mtu.clamp(MIN_MTU, MAX_MTU);
    let client_wants_synex = syn_pkt
        .syn_ex
        .is_some_and(|ex| (ex.flags & RDPUDP_VERSION_INFO_VALID) != 0);

    let syn_ack_pkt = build_syn_ack_packet(
        client_isn,
        server_isn,
        negotiated_up_mtu,
        negotiated_down_mtu,
        client_wants_synex,
    );
    let Ok(raw_syn_ack) = syn_ack_pkt.encode() else {
        return;
    };
    // Pad SYN+ACK with zeros to match MTU-probing client SYN packets (MS-RDPEUDP 3.1.5.1.2)
    // while never exceeding `syn_raw_len` (zero UDP amplification).
    let syn_ack_wire = if syn_raw_len >= usize::from(MIN_MTU) {
        let target_len = syn_raw_len
            .min(usize::from(negotiated_down_mtu))
            .max(raw_syn_ack.len());
        let mut padded = BytesMut::with_capacity(target_len);
        padded.extend_from_slice(&raw_syn_ack);
        padded.resize(target_len, 0);
        padded.freeze()
    } else {
        raw_syn_ack
    };

    info!(
        peer = %peer,
        syn_len = syn_raw_len,
        syn_flags = format_args!("0x{:04x}", syn_pkt.header.flags),
        client_isn,
        server_isn,
        up_mtu = negotiated_up_mtu,
        down_mtu = negotiated_down_mtu,
        syn_ex = ?syn_pkt.syn_ex,
        syn_ack_len = syn_ack_wire.len(),
        "Received RDPEUDP SYN; sending SYN+ACK"
    );

    if let Err(err) = socket.send_to(&syn_ack_wire, peer).await {
        warn!(peer = %peer, error = %err, "Failed sending RDPEUDP SYN+ACK");
        return;
    }

    // Complete 3-way handshake: wait for client ACK acknowledging `server_isn`.
    let handshake_timeout = tokio::time::sleep(HANDSHAKE_TIMEOUT);
    tokio::pin!(handshake_timeout);
    let mut retransmit_tick = tokio::time::interval(HANDSHAKE_RETRANSMIT_INTERVAL);
    retransmit_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so we wait 250ms before retransmitting SYN+ACK.
    retransmit_tick.tick().await;

    let (peer_recv_window, first_ack_pkt) = loop {
        tokio::select! {
            () = &mut handshake_timeout => {
                warn!(peer = %peer, "RDPEUDP handshake timed out waiting for client ACK");
                return;
            }
            _ = retransmit_tick.tick() => {
                let _ = socket.send_to(&syn_ack_wire, peer).await;
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            maybe_dgram = rx_from_mux.recv() => {
                let Some(dgram) = maybe_dgram else {
                    return;
                };
                let dgram_len = dgram.len();
                let pkt = match RdpeudpPacket::decode(dgram) {
                    Ok(pkt) => pkt,
                    Err(err) => {
                        warn!(
                            peer = %peer,
                            dgram_len,
                            error = %err,
                            "Ignoring undecodable packet during RDPEUDP handshake"
                        );
                        continue;
                    }
                };
                if (pkt.header.flags & FLAG_FIN) != 0 {
                    warn!(peer = %peer, "Peer sent FIN during RDPEUDP handshake");
                    return;
                }
                if (pkt.header.flags & FLAG_SYN) != 0 && (pkt.header.flags & FLAG_ACK) == 0 {
                    // Duplicate client SYN -> retransmit SYN+ACK immediately.
                    let _ = socket.send_to(&syn_ack_wire, peer).await;
                    continue;
                }
                if (pkt.header.flags & FLAG_ACK) != 0
                    && (pkt.header.flags & FLAG_SYN) == 0
                    && sn_le(server_isn, pkt.header.sn_source_ack)
                {
                    break (pkt.header.receive_window_size, pkt);
                }
                warn!(
                    peer = %peer,
                    dgram_len,
                    flags = format_args!("0x{:04x}", pkt.header.flags),
                    sn_source_ack = pkt.header.sn_source_ack,
                    expected_isn = server_isn,
                    "Ignoring unexpected packet during RDPEUDP handshake"
                );
            }
        }
    };

    info!(
        peer = %peer,
        up_mtu = negotiated_up_mtu,
        down_mtu = negotiated_down_mtu,
        synex = client_wants_synex,
        "RDPEUDP v1 handshake completed"
    );

    let (app_stream, driver_stream) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    if accepted_tx.send((peer, app_stream)).await.is_err() {
        return;
    }

    let mut state = ConnectedState::new(
        socket,
        peer,
        server_isn,
        client_isn,
        negotiated_down_mtu,
        peer_recv_window,
    );
    // Process any piggybacked DATA carried on the handshake-completing ACK packet.
    state.handle_incoming_packet(first_ack_pkt).await;
    state.run(driver_stream, rx_from_mux, shutdown_rx).await;
}

/// Builds a server `SYN | ACK` (plus optional `SYNEX` negotiating v1) packet.
const fn build_syn_ack_packet(
    client_isn: u32,
    server_isn: u32,
    upstream_mtu: u16,
    downstream_mtu: u16,
    include_synex: bool,
) -> RdpeudpPacket {
    let mut flags = FLAG_SYN | FLAG_ACK;
    let syn_ex = if include_synex {
        flags |= FLAG_SYNEX;
        Some(SynDataEx {
            flags: RDPUDP_VERSION_INFO_VALID,
            udp_version: RDPUDP_PROTOCOL_VERSION_1,
        })
    } else {
        None
    };

    RdpeudpPacket {
        header: FecHeader {
            sn_source_ack: client_isn,
            receive_window_size: DEFAULT_RECV_WINDOW,
            flags,
        },
        syn_data: Some(SynData {
            initial_seq_num: server_isn,
            upstream_mtu,
            downstream_mtu,
        }),
        correlation_id: None,
        syn_ex,
        ack_vector: None,
        ack_of_acks: None,
        source_header: None,
        payload: Bytes::new(),
    }
}

/// Active reliable state machine for a single connected `MS-RDPEUDP` v1 peer.
#[allow(clippy::struct_excessive_bools)]
struct ConnectedState {
    /// Shared UDP socket used to send datagrams back to `peer`.
    socket: Arc<UdpSocket>,
    /// Remote peer socket address.
    peer: SocketAddr,
    /// Next 32-bit sequence number to assign to an outgoing `DATA` packet.
    send_next_sn: u32,
    /// Highest contiguous 32-bit sequence number acknowledged by the peer.
    local_cum_acked_sn: u32,
    /// Most recent `snAckOfAcksSeqNum` transmitted to the peer.
    last_sent_aoa_sn: u32,
    /// Whether an `RDPUDP_FLAG_ACK_OF_ACKS` update should be piggybacked on the next packet.
    aoa_pending: bool,
    /// Whether `RDPUDP_FLAG_CWR` should be set on the next outgoing `DATA` packet.
    cwr_pending: bool,
    /// Unacknowledged outgoing `DATA` packets ordered by sequence number.
    unacked: VecDeque<SentPacket>,
    /// Peer's most recently advertised receive window.
    peer_recv_window: u16,
    /// Congestion-capped send window (reduced on `FLAG_CN`, grows linearly on clean ACKs).
    cwnd: u16,
    /// Negotiated downstream MTU in bytes for capping outgoing datagram size.
    downstream_mtu: usize,
    /// Maximum application payload bytes per outgoing `DATA` datagram.
    max_payload: usize,
    /// Smoothed RTT estimate in milliseconds.
    srtt_ms: u64,
    /// Active retransmission timeout in milliseconds.
    rto_ms: u64,
    /// Next expected monotonic 64-bit receive sequence index (starts at 1 = `peer_isn + 1`).
    recv_next_u64: u64,
    /// Highest contiguous 32-bit sequence number received from the peer.
    recv_contiguous_sn: u32,
    /// Highest unwrapped 64-bit receive sequence index observed from the peer (`0` = `peer_isn`).
    recv_highest_u64: u64,
    /// Highest 32-bit sequence number observed from the peer (`snSourceAck`).
    recv_highest_sn: u32,
    /// Peer-acknowledged `AckVector` floor (`0` = `peer_isn`); `AckVector` covers `> recv_aoa_u64`.
    recv_aoa_u64: u64,
    /// 32-bit sequence number corresponding to `recv_aoa_u64`.
    recv_aoa_sn: u32,
    /// Out-of-order received payloads keyed by unwrapped 64-bit sequence index.
    reorder_buf: BTreeMap<u64, Bytes>,
    /// Contiguous reassembled byte chunks waiting to be written into `driver_write`.
    pending_to_app: VecDeque<Bytes>,
    /// Total byte count currently queued inside `pending_to_app`.
    pending_app_bytes: usize,
    /// Number of newly received packets since the last transmitted ACK.
    unacked_rx_count: u16,
    /// Whether an ACK needs to be transmitted soon.
    ack_dirty: bool,
    /// Whether we last advertised a zero receive window to the peer.
    advertised_zero_window: bool,
    /// Timestamp of the last valid packet received from the peer.
    last_rx: Instant,
    /// Set once the peer sends `FLAG_FIN`.
    peer_fin: bool,
}

impl ConnectedState {
    /// Initializes reliable transfer state immediately after the 3-way handshake succeeds.
    fn new(
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        local_isn: u32,
        peer_isn: u32,
        downstream_mtu: u16,
        peer_recv_window: u16,
    ) -> Self {
        let mtu = usize::from(downstream_mtu).max(usize::from(MIN_MTU));
        let max_payload = mtu.saturating_sub(DATA_PACKET_OVERHEAD).max(256);
        let initial_window = peer_recv_window.clamp(1, MAX_SEND_WINDOW);
        Self {
            socket,
            peer,
            send_next_sn: local_isn.wrapping_add(1),
            local_cum_acked_sn: local_isn,
            last_sent_aoa_sn: local_isn,
            aoa_pending: false,
            cwr_pending: false,
            unacked: VecDeque::new(),
            peer_recv_window: initial_window,
            cwnd: initial_window,
            downstream_mtu: mtu,
            max_payload,
            srtt_ms: INITIAL_RTO_MS / 2,
            rto_ms: INITIAL_RTO_MS,
            recv_next_u64: 1,
            recv_contiguous_sn: peer_isn,
            recv_highest_u64: 0,
            recv_highest_sn: peer_isn,
            recv_aoa_u64: 0,
            recv_aoa_sn: peer_isn,
            reorder_buf: BTreeMap::new(),
            pending_to_app: VecDeque::new(),
            pending_app_bytes: 0,
            unacked_rx_count: 0,
            ack_dirty: false,
            advertised_zero_window: false,
            last_rx: Instant::now(),
            peer_fin: false,
        }
    }

    /// Computes our current advertised receive window based on reorder and app backlog.
    fn advertised_window(&self) -> u16 {
        if self.pending_app_bytes >= MAX_PENDING_APP_BYTES {
            return 0;
        }
        let buffered = u16::try_from(self.reorder_buf.len()).unwrap_or(DEFAULT_RECV_WINDOW);
        DEFAULT_RECV_WINDOW.saturating_sub(buffered).max(1)
    }

    /// Effective number of packets allowed in flight.
    fn effective_send_window(&self) -> usize {
        let limit = self
            .peer_recv_window
            .min(self.cwnd)
            .clamp(1, MAX_SEND_WINDOW);
        usize::from(limit)
    }

    /// Drives bidirectional transfer until peer `FIN`, local close, idle timeout, or shutdown.
    async fn run(
        mut self,
        driver_stream: DuplexStream,
        mut rx_from_mux: mpsc::Receiver<Bytes>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let (mut driver_read, mut driver_write) = tokio::io::split(driver_stream);
        let mut read_buf = vec![0u8; self.max_payload];
        let mut tick = tokio::time::interval(DRIVER_TICK_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut local_eof = false;

        loop {
            if self.peer_fin && self.pending_to_app.is_empty() {
                break;
            }

            let can_send = !local_eof && self.unacked.len() < self.effective_send_window();
            let has_app_data = !self.pending_to_app.is_empty();

            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_dgram = rx_from_mux.recv() => {
                    let Some(dgram) = maybe_dgram else {
                        break;
                    };
                    let dgram_len = dgram.len();
                    match RdpeudpPacket::decode(dgram) {
                        Ok(pkt) => self.handle_incoming_packet(pkt).await,
                        Err(err) => {
                            warn!(
                                peer = %self.peer,
                                dgram_len,
                                error = %err,
                                "Ignoring undecodable RDPEUDP packet"
                            );
                        }
                    }
                }
                read_res = driver_read.read(&mut read_buf), if can_send => {
                    match read_res {
                        Ok(0) | Err(_) => {
                            local_eof = true;
                        }
                        Ok(n) => {
                            if let Some(slice) = read_buf.get(..n) {
                                self.send_new_data(Bytes::copy_from_slice(slice)).await;
                            }
                        }
                    }
                }
                write_res = write_front_chunk(&mut driver_write, &mut self.pending_to_app), if has_app_data => {
                    if let Ok(written) = write_res {
                        self.pending_app_bytes = self.pending_app_bytes.saturating_sub(written);
                        if self.advertised_zero_window
                            && self.pending_app_bytes < (MAX_PENDING_APP_BYTES / 2)
                        {
                            self.ack_dirty = true;
                        }
                    } else {
                        break;
                    }
                }
                _ = tick.tick() => {
                    if self.last_rx.elapsed() >= IDLE_TIMEOUT {
                        debug!(peer = %self.peer, "RDPEUDP session idle timeout");
                        break;
                    }
                    if self.ack_dirty || self.aoa_pending {
                        self.send_ack(true).await;
                    }
                    self.retransmit_expired().await;
                    if local_eof
                        && self.unacked.is_empty()
                        && self.pending_to_app.is_empty()
                        && self.last_rx.elapsed() >= LOCAL_EOF_LINGER
                    {
                        break;
                    }
                }
            }
        }

        if !self.peer_fin {
            self.send_fin().await;
        }
        drop(driver_write);
    }

    /// Processes one decoded incoming packet (ACK/SACK, AOA, CN, DATA, and FIN).
    async fn handle_incoming_packet(&mut self, pkt: RdpeudpPacket) {
        self.last_rx = Instant::now();
        let flags = pkt.header.flags;

        if pkt.header.receive_window_size > 0 {
            self.peer_recv_window = pkt.header.receive_window_size.min(MAX_SEND_WINDOW);
        }

        if (flags & FLAG_CN) != 0 {
            // Back off send window on explicit congestion notification.
            self.cwnd = (self.cwnd / 2).max(8);
            self.cwr_pending = true;
        }

        if let Some(sn_aoa) = pkt.ack_of_acks {
            self.process_aoa(sn_aoa);
        }

        if (flags & FLAG_ACK) != 0 && (flags & FLAG_SYN) == 0 {
            self.process_ack(pkt.header.sn_source_ack, pkt.ack_vector.as_deref())
                .await;
        }

        if let Some(src) = pkt.source_header {
            self.process_data(src.sn_source_start, pkt.payload).await;
        }

        if (flags & FLAG_FIN) != 0 {
            self.peer_fin = true;
            self.send_ack(false).await;
        }
    }

    /// Advances the local `AckVector` floor when the peer acknowledges our previous ACKs (`FLAG_AOA`).
    fn process_aoa(&mut self, sn_aoa: u32) {
        let delta = sn_diff(sn_aoa, self.recv_aoa_sn);
        if delta <= 0 {
            return;
        }
        let Ok(delta_u32) = u32::try_from(delta) else {
            return;
        };
        let contiguous_u64 = self.recv_next_u64.saturating_sub(1);
        let max_advance = contiguous_u64.saturating_sub(self.recv_aoa_u64);
        let advance = u64::from(delta_u32).min(max_advance);
        if advance > 0 {
            self.recv_aoa_u64 = self.recv_aoa_u64.saturating_add(advance);
            let advance_u32 = u32::try_from(advance).unwrap_or(0);
            self.recv_aoa_sn = self.recv_aoa_sn.wrapping_add(advance_u32);
        }
    }

    /// Applies descending `MS-RDPEUDP` `AckVector` (anchored at `snSourceAck`), drains newly
    /// cumulatively acknowledged packets, schedules `FLAG_AOA`, and triggers fast retransmit.
    async fn process_ack(&mut self, sn_source_ack: u32, ack_vector: Option<&[AckVectorEntry]>) {
        if self.unacked.is_empty() {
            return;
        }
        // Ignore ACKs claiming to acknowledge unsent sequence numbers.
        if sn_diff(sn_source_ack, self.send_next_sn) >= 0 {
            return;
        }

        let now = Instant::now();
        let mut received_entries_len = 0usize;

        if let Some(entries) = ack_vector
            && !entries.is_empty()
        {
            received_entries_len = entries.len();
            // Walk AckVector descending starting at `sn_source_ack` (MS-RDPEUDP 2.2.2.7 / 4.2.1).
            let mut cursor_sn = sn_source_ack;
            for entry in entries {
                let count = u32::from(entry.count);
                if entry.state == ACK_STATE_RECEIVED {
                    let run_low = cursor_sn.wrapping_sub(count.saturating_sub(1));
                    let run_high = cursor_sn;
                    for pkt in &mut self.unacked {
                        if sn_le(run_low, pkt.sn) && sn_le(pkt.sn, run_high) {
                            pkt.acked_by_vector = true;
                        }
                    }
                }
                cursor_sn = cursor_sn.wrapping_sub(count);
            }
        } else {
            // Bare ACK or empty AckVector: treat `sn_source_ack` as cumulative.
            for pkt in &mut self.unacked {
                if sn_le(pkt.sn, sn_source_ack) {
                    pkt.acked_by_vector = true;
                }
            }
        }

        let mut acked_any = false;
        while let Some(front) = self.unacked.front() {
            if front.acked_by_vector {
                if let Some(pkt) = self.unacked.pop_front() {
                    acked_any = true;
                    if sn_diff(pkt.sn, self.local_cum_acked_sn) > 0 {
                        self.local_cum_acked_sn = pkt.sn;
                    }
                    if pkt.retransmits == 0 {
                        let sample_ms =
                            u64::try_from(now.saturating_duration_since(pkt.first_tx).as_millis())
                                .unwrap_or(MAX_RTO_MS)
                                .clamp(5, MAX_RTO_MS);
                        // Exponential moving average: srtt = 7/8 * srtt + 1/8 * sample.
                        self.srtt_ms =
                            (self.srtt_ms.saturating_mul(7).saturating_add(sample_ms)) / 8;
                        self.rto_ms = self.srtt_ms.saturating_mul(2).clamp(MIN_RTO_MS, MAX_RTO_MS);
                    }
                }
            } else {
                break;
            }
        }

        if acked_any && self.cwnd < self.peer_recv_window {
            self.cwnd = self.cwnd.saturating_add(1).min(self.peer_recv_window);
        }

        let aoa_gap = sn_diff(self.local_cum_acked_sn, self.last_sent_aoa_sn);
        if aoa_gap >= AOA_PACKET_INTERVAL || (aoa_gap > 0 && received_entries_len >= 8) {
            self.aoa_pending = true;
        }

        if self.unacked.is_empty() {
            return;
        }

        // Fast retransmit packets that are still missing behind >= 2 selectively ACKed packets.
        let min_gap = Duration::from_millis((self.srtt_ms / 2).max(20));
        let mut to_retransmit: Vec<(u32, Bytes)> = Vec::new();
        let mut higher_sacks: usize = 0;

        for pkt in self.unacked.iter_mut().rev() {
            if pkt.acked_by_vector {
                higher_sacks = higher_sacks.saturating_add(1);
            } else if higher_sacks >= FAST_RETRANSMIT_SACK_THRESHOLD
                && now.saturating_duration_since(pkt.last_tx) >= min_gap
                && to_retransmit.len() < MAX_RETRANSMIT_BURST
            {
                pkt.last_tx = now;
                pkt.retransmits = pkt.retransmits.saturating_add(1);
                to_retransmit.push((pkt.sn, pkt.payload.clone()));
            }
        }

        for (sn, payload) in to_retransmit {
            self.transmit_data_packet(sn, payload).await;
        }
    }

    /// Inserts an incoming `DATA` packet into the reorder buffer and drains contiguous chunks.
    async fn process_data(&mut self, sn: u32, payload: Bytes) {
        let expected_sn = self.recv_contiguous_sn.wrapping_add(1);
        let delta = sn_diff(sn, expected_sn);
        if delta < 0 {
            if self.recv_next_u64 == 1 {
                warn!(
                    peer = %self.peer,
                    sn,
                    expected_sn,
                    delta,
                    payload_len = payload.len(),
                    "Dropped first RDPEUDP DATA packet before expected sequence number"
                );
            }
            // Duplicate already-delivered packet: nudge peer with an ACK so it stops retrying.
            self.ack_dirty = true;
            return;
        }

        let Ok(delta_u32) = u32::try_from(delta) else {
            return;
        };
        if delta_u32 >= u32::from(DEFAULT_RECV_WINDOW) {
            return;
        }

        let seq_u64 = self.recv_next_u64.saturating_add(u64::from(delta_u32));
        if seq_u64 > self.recv_highest_u64 {
            let bump = seq_u64.saturating_sub(self.recv_highest_u64);
            self.recv_highest_u64 = seq_u64;
            let bump_u32 = u32::try_from(bump).unwrap_or(0);
            self.recv_highest_sn = self.recv_highest_sn.wrapping_add(bump_u32);
        }

        let is_out_of_order = delta_u32 > 0;
        self.reorder_buf.entry(seq_u64).or_insert(payload);

        while let Some(chunk) = self.reorder_buf.remove(&self.recv_next_u64) {
            if !chunk.is_empty() {
                self.pending_app_bytes = self.pending_app_bytes.saturating_add(chunk.len());
                self.pending_to_app.push_back(chunk);
            }
            self.recv_next_u64 = self.recv_next_u64.saturating_add(1);
            self.recv_contiguous_sn = self.recv_contiguous_sn.wrapping_add(1);
        }

        self.ack_dirty = true;
        self.unacked_rx_count = self.unacked_rx_count.saturating_add(1);
        if is_out_of_order || self.unacked_rx_count >= ACK_BATCH_THRESHOLD {
            self.send_ack(false).await;
        }
    }

    /// Assigns the next sequence number, transmits a `DATA` packet, and records it for ARQ.
    async fn send_new_data(&mut self, payload: Bytes) {
        let sn = self.send_next_sn;
        self.send_next_sn = self.send_next_sn.wrapping_add(1);
        let now = Instant::now();
        self.unacked.push_back(SentPacket {
            sn,
            payload: payload.clone(),
            first_tx: now,
            last_tx: now,
            retransmits: 0,
            acked_by_vector: false,
        });
        self.transmit_data_packet(sn, payload).await;
    }

    /// Encodes and transmits an `ACK + DATA` source packet (`MS-RDPEUDP` 3.1.5.1.4) on the UDP socket.
    async fn transmit_data_packet(&mut self, sn: u32, payload: Bytes) {
        let window = self.advertised_window();
        self.advertised_zero_window = window == 0;

        let mut flags = FLAG_ACK | FLAG_DATA;
        if self.cwr_pending {
            flags |= FLAG_CWR;
            self.cwr_pending = false;
        }

        let ack_of_acks = if self.aoa_pending {
            flags |= FLAG_AOA;
            self.aoa_pending = false;
            self.last_sent_aoa_sn = self.local_cum_acked_sn;
            Some(self.local_cum_acked_sn)
        } else {
            None
        };

        let mut ack_vector = build_ack_vector(
            self.recv_next_u64,
            self.recv_highest_u64,
            self.recv_aoa_u64,
            &self.reorder_buf,
        );
        // Ensure piggybacked AckVector never pushes the datagram over the negotiated MTU.
        let fixed_overhead = FEC_HEADER_LEN
            .saturating_add(SOURCE_PAYLOAD_HEADER_LEN)
            .saturating_add(if ack_of_acks.is_some() {
                AOA_HEADER_LEN
            } else {
                0
            })
            .saturating_add(4) // uAckVectorSize (2) + worst-case padding (2)
            .saturating_add(payload.len());
        let max_ack_bytes = self.downstream_mtu.saturating_sub(fixed_overhead);
        if ack_vector.len() > max_ack_bytes {
            ack_vector.truncate(max_ack_bytes);
        }

        let pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: self.recv_highest_sn,
                receive_window_size: window,
                flags,
            },
            syn_data: None,
            correlation_id: None,
            syn_ex: None,
            ack_vector: Some(ack_vector),
            ack_of_acks,
            source_header: Some(SourcePayloadHeader {
                sn_coded: sn,
                sn_source_start: sn,
            }),
            payload,
        };
        if let Ok(wire) = pkt.encode() {
            let _ = self.socket.send_to(&wire, self.peer).await;
            self.ack_dirty = false;
            self.unacked_rx_count = 0;
        }
    }

    /// Transmits an `ACK` packet (`MS-RDPEUDP` 3.1.5.1.2) with `snSourceAck`, descending RLE
    /// `AckVector`, and optional `RDPUDP_ACK_OF_ACKVECTOR_HEADER`.
    async fn send_ack(&mut self, delayed: bool) {
        let window = self.advertised_window();
        self.advertised_zero_window = window == 0;
        let ack_vector = build_ack_vector(
            self.recv_next_u64,
            self.recv_highest_u64,
            self.recv_aoa_u64,
            &self.reorder_buf,
        );
        let mut flags = if delayed {
            FLAG_ACK | FLAG_ACKDELAYED
        } else {
            FLAG_ACK
        };
        let ack_of_acks = if self.aoa_pending {
            flags |= FLAG_AOA;
            self.aoa_pending = false;
            self.last_sent_aoa_sn = self.local_cum_acked_sn;
            Some(self.local_cum_acked_sn)
        } else {
            None
        };
        let pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: self.recv_highest_sn,
                receive_window_size: window,
                flags,
            },
            syn_data: None,
            correlation_id: None,
            syn_ex: None,
            ack_vector: Some(ack_vector),
            ack_of_acks,
            source_header: None,
            payload: Bytes::new(),
        };
        if let Ok(wire) = pkt.encode() {
            let _ = self.socket.send_to(&wire, self.peer).await;
        }
        self.ack_dirty = false;
        self.unacked_rx_count = 0;
    }

    /// Retransmits unacknowledged packets whose RTO timer has expired.
    async fn retransmit_expired(&mut self) {
        if self.unacked.is_empty() {
            return;
        }
        let now = Instant::now();
        let rto = Duration::from_millis(self.rto_ms);
        let sack_rto = Duration::from_millis(self.rto_ms.saturating_mul(2).min(MAX_RTO_MS));

        let mut to_send: Vec<(u32, Bytes)> = Vec::new();
        let mut any_timeout = false;

        for pkt in &mut self.unacked {
            if to_send.len() >= MAX_RETRANSMIT_BURST {
                break;
            }
            let threshold = if pkt.acked_by_vector { sack_rto } else { rto };
            if now.saturating_duration_since(pkt.last_tx) >= threshold {
                pkt.last_tx = now;
                pkt.retransmits = pkt.retransmits.saturating_add(1);
                to_send.push((pkt.sn, pkt.payload.clone()));
                any_timeout = true;
            }
        }

        if any_timeout {
            self.rto_ms = self
                .rto_ms
                .saturating_mul(3)
                .saturating_div(2)
                .clamp(MIN_RTO_MS, MAX_RTO_MS);
        }

        for (sn, payload) in to_send {
            self.transmit_data_packet(sn, payload).await;
        }
    }

    /// Sends a best-effort `FIN` packet to cleanly close the peer session.
    async fn send_fin(&self) {
        let pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: self.recv_highest_sn,
                receive_window_size: 0,
                flags: FLAG_FIN,
            },
            syn_data: None,
            correlation_id: None,
            syn_ex: None,
            ack_vector: None,
            ack_of_acks: None,
            source_header: None,
            payload: Bytes::new(),
        };
        if let Ok(wire) = pkt.encode() {
            let _ = self.socket.send_to(&wire, self.peer).await;
        }
    }
}

/// Writes the front chunk of `queue` into `writer`, advancing or popping the chunk on success.
async fn write_front_chunk(
    writer: &mut tokio::io::WriteHalf<DuplexStream>,
    queue: &mut VecDeque<Bytes>,
) -> std::io::Result<usize> {
    let Some(front) = queue.front() else {
        return Ok(0);
    };
    let written = writer.write(front).await?;
    if written == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "duplex write closed",
        ));
    }
    if let Some(mut chunk) = queue.pop_front()
        && written < chunk.len()
    {
        chunk.advance(written);
        queue.push_front(chunk);
    }
    Ok(written)
}

/// Test-only `MS-RDPEUDP` v1 client connector supporting simulated packet drop for integration tests.
#[cfg(test)]
pub async fn connect_test_client(
    server_addr: SocketAddr,
    drop_every_nth_tx: Option<usize>,
) -> Result<RdpeudpStream> {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client_isn = random_isn();
    let syn_pkt = RdpeudpPacket {
        header: FecHeader {
            sn_source_ack: 0xFFFF_FFFF,
            receive_window_size: DEFAULT_RECV_WINDOW,
            flags: FLAG_SYN | FLAG_SYNEX,
        },
        syn_data: Some(SynData {
            initial_seq_num: client_isn,
            upstream_mtu: MAX_MTU,
            downstream_mtu: MAX_MTU,
        }),
        correlation_id: None,
        syn_ex: Some(SynDataEx {
            flags: RDPUDP_VERSION_INFO_VALID,
            udp_version: 0x0002, // Offer v2 to verify server negotiates v1.
        }),
        ack_vector: None,
        ack_of_acks: None,
        source_header: None,
        payload: Bytes::new(),
    };
    let mut syn_wire = BytesMut::from(syn_pkt.encode()?.as_ref());
    // Pad client SYN to 1232 bytes just like Windows mstsc.exe MTU probing.
    syn_wire.resize(usize::from(MAX_MTU), 0);
    socket.send_to(&syn_wire, server_addr).await?;

    let mut recv_buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut recv_buf))
        .await
        .context("timed out waiting for SYN+ACK")??;
    let syn_ack = RdpeudpPacket::decode(Bytes::copy_from_slice(
        recv_buf.get(..n).unwrap_or_default(),
    ))?;
    let server_syn = syn_ack.syn_data.context("server SYN+ACK missing SynData")?;
    let negotiated_ver = syn_ack.syn_ex.map(|ex| ex.udp_version);
    if negotiated_ver != Some(RDPUDP_PROTOCOL_VERSION_1) {
        bail!("expected negotiated RDPEUDP v1, got {negotiated_ver:?}");
    }

    // Complete 3-way handshake with client ACK.
    let ack_pkt = RdpeudpPacket {
        header: FecHeader {
            sn_source_ack: server_syn.initial_seq_num,
            receive_window_size: DEFAULT_RECV_WINDOW,
            flags: FLAG_ACK,
        },
        syn_data: None,
        correlation_id: None,
        syn_ex: None,
        ack_vector: Some(Vec::new()),
        ack_of_acks: None,
        source_header: None,
        payload: Bytes::new(),
    };
    socket.send_to(&ack_pkt.encode()?, server_addr).await?;

    let (app_stream, driver_stream) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    let (tx_in, rx_in) = mpsc::channel(PEER_RX_QUEUE_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let sock_rx = Arc::clone(&socket);
    tokio::spawn(async move {
        let _keep_shutdown_alive = shutdown_tx;
        let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
        let mut rx_count: usize = 0;
        while let Ok((len, _)) = sock_rx.recv_from(&mut buf).await {
            rx_count = rx_count.saturating_add(1);
            if let Some(nth) = drop_every_nth_tx
                && nth > 0
                && rx_count.is_multiple_of(nth)
            {
                // Deliberately drop every Nth incoming datagram to exercise ARQ retransmission.
                continue;
            }
            if let Some(slice) = buf.get(..len)
                && tx_in.send(Bytes::copy_from_slice(slice)).await.is_err()
            {
                break;
            }
        }
    });

    let state = ConnectedState::new(
        socket,
        server_addr,
        client_isn,
        server_syn.initial_seq_num,
        server_syn.upstream_mtu,
        syn_ack.header.receive_window_size,
    );
    tokio::spawn(async move {
        state.run(driver_stream, rx_in, shutdown_rx).await;
    });

    Ok(app_stream)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn syn_with_correlation_id_synex_and_mtu_padding_roundtrips() {
        let corr = [0x42u8; 16];
        let pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: 0xFFFF_FFFF,
                receive_window_size: 64,
                flags: FLAG_SYN | FLAG_CORRELATION_ID | FLAG_SYNEX,
            },
            syn_data: Some(SynData {
                initial_seq_num: 0x1234_5678,
                upstream_mtu: 1232,
                downstream_mtu: 1232,
            }),
            correlation_id: Some(corr),
            syn_ex: Some(SynDataEx {
                flags: RDPUDP_VERSION_INFO_VALID,
                udp_version: RDPUDP_PROTOCOL_VERSION_1,
            }),
            ack_vector: None,
            ack_of_acks: None,
            source_header: None,
            payload: Bytes::new(),
        };

        let mut wire = BytesMut::from(pkt.encode().unwrap().as_ref());
        // Append trailing zero MTU-probe padding as Windows mstsc.exe does.
        wire.resize(1232, 0);

        let decoded = RdpeudpPacket::decode(wire.freeze()).unwrap();
        assert_eq!(decoded, pkt);
    }

    #[test]
    fn ack_vector_dword_padding_and_aoa_data_roundtrip() {
        // Test all 4 possible AckVector lengths modulo 4 (0, 1, 2, 3) followed by AOA + DATA.
        for vec_len in 0..=5usize {
            let entries: Vec<AckVectorEntry> = (0..vec_len)
                .map(|i| AckVectorEntry {
                    state: if i % 2 == 0 {
                        ACK_STATE_NOT_YET_RECEIVED
                    } else {
                        ACK_STATE_RECEIVED
                    },
                    count: u8::try_from((i % 10) + 1).unwrap(),
                })
                .collect();
            let pkt = RdpeudpPacket {
                header: FecHeader {
                    sn_source_ack: 100,
                    receive_window_size: 256,
                    flags: FLAG_ACK | FLAG_AOA | FLAG_DATA,
                },
                syn_data: None,
                correlation_id: None,
                syn_ex: None,
                ack_vector: Some(entries),
                ack_of_acks: Some(99),
                source_header: Some(SourcePayloadHeader {
                    sn_coded: 501,
                    sn_source_start: 501,
                }),
                payload: Bytes::from_static(b"hello rdpeudp"),
            };

            let wire = pkt.encode().unwrap();
            // Verify AckVector + padding keeps AOA on a 4-byte boundary.
            let expected_ack_block = 2 + vec_len + ack_vector_padding(vec_len);
            assert_eq!(expected_ack_block % 4, 0);
            let decoded = RdpeudpPacket::decode(wire).unwrap();
            assert_eq!(decoded, pkt);
        }
    }

    #[test]
    fn build_ack_vector_rle_encodes_gaps_and_received_runs() {
        let mut reorder = BTreeMap::new();
        // Contiguous received 1..=9 (recv_next_u64 = 10), peer AOA at 7 (floor = 8):
        // missing 10..=11 (2 missing), received 12..=14 (3 received),
        // missing 15 (1 missing), received 16 (1 received).
        // Descending from 16 down to 8:
        //   16: RECEIVED(1), 15: MISSING(1), 14..=12: RECEIVED(3),
        //   11..=10: MISSING(2), 9..=8: RECEIVED(2).
        reorder.insert(12, Bytes::new());
        reorder.insert(13, Bytes::new());
        reorder.insert(14, Bytes::new());
        reorder.insert(16, Bytes::new());

        let vec = build_ack_vector(10, 16, 7, &reorder);
        assert_eq!(
            vec,
            vec![
                AckVectorEntry {
                    state: ACK_STATE_RECEIVED,
                    count: 1
                },
                AckVectorEntry {
                    state: ACK_STATE_NOT_YET_RECEIVED,
                    count: 1
                },
                AckVectorEntry {
                    state: ACK_STATE_RECEIVED,
                    count: 3
                },
                AckVectorEntry {
                    state: ACK_STATE_NOT_YET_RECEIVED,
                    count: 2
                },
                AckVectorEntry {
                    state: ACK_STATE_RECEIVED,
                    count: 2
                },
            ]
        );

        // In-order contiguous packets 1..=5 with AOA at 0 -> single RECEIVED(5) entry (0x04).
        let in_order = build_ack_vector(6, 5, 0, &BTreeMap::new());
        assert_eq!(
            in_order,
            vec![AckVectorEntry {
                state: ACK_STATE_RECEIVED,
                count: 5
            }]
        );
        assert_eq!(in_order[0].to_wire_byte(), 0x04);
    }

    #[test]
    fn golden_ms_rdpeudp_section_4_2_1_and_4_2_3_wire_packets() {
        // [MS-RDPEUDP] Section 4.2.1 Source Packet (FLAG_ACK | FLAG_DATA = 0x000C).
        let sec_4_2_1 = Bytes::from_static(&[
            0xD6, 0xCF, 0x0A, 0xB8, 0x04, 0x00, 0x00, 0x0C, // FEC header
            0x00, 0x01, 0x04, 0x00, // AckVector (size=1, 0x04=RECEIVED*5, pad=0x00)
            0xEC, 0x47, 0x1A, 0xE4, 0xEC, 0x47, 0x1A, 0xE4, // SourcePayloadHeader
            0x17, 0x03, 0x03, 0x00, 0x40, 0xBB, // TLS payload prefix
        ]);
        let decoded_4_2_1 = RdpeudpPacket::decode(sec_4_2_1.clone()).unwrap();
        assert_eq!(decoded_4_2_1.header.sn_source_ack, 0xD6CF_0AB8);
        assert_eq!(decoded_4_2_1.header.receive_window_size, 1024);
        assert_eq!(decoded_4_2_1.header.flags, FLAG_ACK | FLAG_DATA);
        assert_eq!(
            decoded_4_2_1.ack_vector,
            Some(vec![AckVectorEntry {
                state: ACK_STATE_RECEIVED,
                count: 5,
            }])
        );
        assert_eq!(decoded_4_2_1.ack_of_acks, None);
        assert_eq!(
            decoded_4_2_1.source_header,
            Some(SourcePayloadHeader {
                sn_coded: 0xEC47_1AE4,
                sn_source_start: 0xEC47_1AE4,
            })
        );
        assert_eq!(
            decoded_4_2_1.payload.as_ref(),
            &[0x17, 0x03, 0x03, 0x00, 0x40, 0xBB]
        );
        assert_eq!(decoded_4_2_1.encode().unwrap(), sec_4_2_1);

        // [MS-RDPEUDP] Section 4.2.3 ACK+AOA+DATA Packet (FLAG_AOA | FLAG_DATA | FLAG_ACK = 0x010C).
        let sec_4_2_3 = Bytes::from_static(&[
            0xD6, 0xCF, 0x0A, 0xB8, 0x04, 0x00, 0x01, 0x0C, // FEC header (uFlags = 0x010C)
            0x00, 0x01, 0x04, 0x00, // AckVector
            0xD6, 0xCF, 0x0A, 0xB8, // RDPUDP_ACK_OF_ACKVECTOR_HEADER (snAckOfAcksSeqNum)
            0xEC, 0x47, 0x1A, 0xE4, 0xEC, 0x47, 0x1A, 0xE4, // SourcePayloadHeader
            0x17, 0x03, 0x03, 0x00, // TLS payload prefix
        ]);
        let decoded_4_2_3 = RdpeudpPacket::decode(sec_4_2_3.clone()).unwrap();
        assert_eq!(decoded_4_2_3.header.flags, FLAG_AOA | FLAG_DATA | FLAG_ACK);
        assert_eq!(decoded_4_2_3.ack_of_acks, Some(0xD6CF_0AB8));
        assert_eq!(
            decoded_4_2_3.source_header,
            Some(SourcePayloadHeader {
                sn_coded: 0xEC47_1AE4,
                sn_source_start: 0xEC47_1AE4,
            })
        );
        assert_eq!(decoded_4_2_3.payload.as_ref(), &[0x17, 0x03, 0x03, 0x00]);
        assert_eq!(decoded_4_2_3.encode().unwrap(), sec_4_2_3);
    }

    #[test]
    fn decodes_bare_eight_byte_handshake_ack_without_ack_vector() {
        let mut raw = BytesMut::with_capacity(FEC_HEADER_LEN);
        raw.put_u32(0x1234_5678);
        raw.put_u16(DEFAULT_RECV_WINDOW);
        raw.put_u16(FLAG_ACK);

        let decoded = RdpeudpPacket::decode(raw.freeze()).expect("bare handshake ACK should parse");
        assert_eq!(decoded.header.sn_source_ack, 0x1234_5678);
        assert_eq!(decoded.header.flags, FLAG_ACK);
        assert!(decoded.ack_vector.is_none());
        assert!(decoded.source_header.is_none());
    }

    #[test]
    fn sequence_number_comparison_handles_wraparound() {
        assert!(sn_le(u32::MAX, 0));
        assert!(sn_le(u32::MAX - 5, 10));
        assert!(!sn_le(10, u32::MAX - 5));
        assert!(sn_le(42, 42));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_reliable_transfer_recovers_from_packet_loss() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut listener = UdpMuxListener::bind("127.0.0.1:0".parse().unwrap(), shutdown_rx)
            .expect("bind loopback UDP listener");
        let addr = listener.local_addr();

        // Drop every 7th packet received by the client to force SACK + fast retransmit + RTO.
        let client_fut = connect_test_client(addr, Some(7));
        let (client_res, server_opt) = tokio::join!(client_fut, listener.accept());
        let client_stream = client_res.expect("client handshake");
        let (_peer, server_stream) = server_opt.expect("server accepted");

        // Stream 64 KiB server -> client and 32 KiB client -> server concurrently.
        let server_payload: Vec<u8> = (0..65_536usize)
            .map(|i| u8::try_from(i.wrapping_mul(31).wrapping_add(7) & 0xFF).unwrap())
            .collect();
        let client_payload: Vec<u8> = (0..32_768usize)
            .map(|i| u8::try_from(i.wrapping_mul(17).wrapping_add(3) & 0xFF).unwrap())
            .collect();

        let sp = server_payload.clone();
        let cp = client_payload.clone();
        let cp_len = cp.len();
        let server_task = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(server_stream);
            let write_fut = async move {
                w.write_all(&sp).await.unwrap();
                w.shutdown().await.unwrap();
            };
            let read_fut = async move {
                let mut got = vec![0u8; cp_len];
                r.read_exact(&mut got).await.unwrap();
                got
            };
            let ((), got) = tokio::join!(write_fut, read_fut);
            assert_eq!(got, cp);
        });

        let sp_len = server_payload.len();
        let (mut cr, mut cw) = tokio::io::split(client_stream);
        let client_write = async move {
            cw.write_all(&client_payload).await.unwrap();
            cw.shutdown().await.unwrap();
        };
        let client_read = async move {
            let mut got = vec![0u8; sp_len];
            cr.read_exact(&mut got).await.unwrap();
            got
        };

        let ((), got_from_server) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(client_write, client_read)
        })
        .await
        .expect("reliable transfer timed out");

        assert_eq!(got_from_server, server_payload);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server task timed out")
            .unwrap();

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::too_many_lines)]
    async fn server_completes_handshake_with_mtu_padded_syn_and_bare_8_byte_ack() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut listener = UdpMuxListener::bind("127.0.0.1:0".parse().unwrap(), shutdown_rx)
            .expect("bind loopback UDP listener");
        let server_addr = listener.local_addr();

        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_isn = 0x0A0B_0C0Du32;
        let syn_pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: 0xFFFF_FFFF,
                receive_window_size: DEFAULT_RECV_WINDOW,
                flags: FLAG_SYN | FLAG_SYNEX,
            },
            syn_data: Some(SynData {
                initial_seq_num: client_isn,
                upstream_mtu: MAX_MTU,
                downstream_mtu: MAX_MTU,
            }),
            correlation_id: None,
            syn_ex: Some(SynDataEx {
                flags: RDPUDP_VERSION_INFO_VALID,
                udp_version: 0x0002,
            }),
            ack_vector: None,
            ack_of_acks: None,
            source_header: None,
            payload: Bytes::new(),
        };
        let mut syn_wire = BytesMut::from(syn_pkt.encode().unwrap().as_ref());
        syn_wire.resize(usize::from(MAX_MTU), 0);
        client_sock.send_to(&syn_wire, server_addr).await.unwrap();

        let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), client_sock.recv_from(&mut buf))
            .await
            .expect("timed out waiting for SYN+ACK")
            .unwrap();
        assert_eq!(
            n,
            usize::from(MAX_MTU),
            "SYN+ACK should match 1232-byte MTU-probing client SYN"
        );
        let syn_ack = RdpeudpPacket::decode(Bytes::copy_from_slice(&buf[..n])).unwrap();
        assert_eq!(syn_ack.header.sn_source_ack, client_isn);
        assert_eq!(
            syn_ack.syn_ex.map(|ex| ex.udp_version),
            Some(RDPUDP_PROTOCOL_VERSION_1)
        );
        let server_isn = syn_ack.syn_data.unwrap().initial_seq_num;

        // Send Windows mstsc.exe-style bare 8-byte ACK (no AckVector header).
        let mut bare_ack = BytesMut::with_capacity(FEC_HEADER_LEN);
        bare_ack.put_u32(server_isn);
        bare_ack.put_u16(DEFAULT_RECV_WINDOW);
        bare_ack.put_u16(FLAG_ACK);
        assert_eq!(bare_ack.len(), 8);
        client_sock.send_to(&bare_ack, server_addr).await.unwrap();

        let (_peer, mut server_stream) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("server must accept bare 8-byte handshake ACK without timing out")
                .expect("listener remained open");

        // Verify a DATA packet from the client arrives on the accepted stream and that
        // server DATA replies carry FLAG_ACK | FLAG_DATA with a non-empty AckVector.
        let data_pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: server_isn,
                receive_window_size: DEFAULT_RECV_WINDOW,
                flags: FLAG_ACK | FLAG_DATA,
            },
            syn_data: None,
            correlation_id: None,
            syn_ex: None,
            ack_vector: Some(Vec::new()),
            ack_of_acks: None,
            source_header: Some(SourcePayloadHeader {
                sn_coded: client_isn.wrapping_add(1),
                sn_source_start: client_isn.wrapping_add(1),
            }),
            payload: Bytes::from_static(b"rdpeudp-ok"),
        };
        client_sock
            .send_to(&data_pkt.encode().unwrap(), server_addr)
            .await
            .unwrap();

        let mut received = [0u8; 10];
        tokio::time::timeout(
            Duration::from_secs(2),
            server_stream.read_exact(&mut received),
        )
        .await
        .expect("timed out reading post-handshake DATA")
        .unwrap();
        assert_eq!(&received, b"rdpeudp-ok");

        // Write a server reply and verify the wire packet obeys MS-RDPEUDP 3.1.5.1.4.
        server_stream.write_all(b"server-hi").await.unwrap();
        server_stream.flush().await.unwrap();

        let mut got_server_data = false;
        for _ in 0..4 {
            let (m, _) =
                tokio::time::timeout(Duration::from_secs(2), client_sock.recv_from(&mut buf))
                    .await
                    .expect("timed out waiting for server DATA reply")
                    .unwrap();
            let reply = RdpeudpPacket::decode(Bytes::copy_from_slice(&buf[..m])).unwrap();
            if reply.source_header.is_some() {
                assert_eq!(
                    reply.header.flags & (FLAG_ACK | FLAG_DATA),
                    FLAG_ACK | FLAG_DATA
                );
                assert_eq!(reply.header.sn_source_ack, client_isn.wrapping_add(1));
                assert_eq!(
                    reply.ack_vector,
                    Some(vec![AckVectorEntry {
                        state: ACK_STATE_RECEIVED,
                        count: 1,
                    }])
                );
                assert_eq!(reply.payload.as_ref(), b"server-hi");
                got_server_data = true;
                break;
            }
        }
        assert!(got_server_data, "expected server ACK+DATA reply packet");

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn server_does_not_amplify_unpadded_syn_response() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let listener = UdpMuxListener::bind("127.0.0.1:0".parse().unwrap(), shutdown_rx)
            .expect("bind loopback UDP listener");
        let server_addr = listener.local_addr();

        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let syn_pkt = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: 0xFFFF_FFFF,
                receive_window_size: DEFAULT_RECV_WINDOW,
                flags: FLAG_SYN | FLAG_SYNEX,
            },
            syn_data: Some(SynData {
                initial_seq_num: 42,
                upstream_mtu: MAX_MTU,
                downstream_mtu: MAX_MTU,
            }),
            correlation_id: None,
            syn_ex: Some(SynDataEx {
                flags: RDPUDP_VERSION_INFO_VALID,
                udp_version: RDPUDP_PROTOCOL_VERSION_1,
            }),
            ack_vector: None,
            ack_of_acks: None,
            source_header: None,
            payload: Bytes::new(),
        };
        let syn_wire = syn_pkt.encode().unwrap();
        client_sock.send_to(&syn_wire, server_addr).await.unwrap();

        let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), client_sock.recv_from(&mut buf))
            .await
            .expect("timed out waiting for unpadded SYN+ACK")
            .unwrap();
        assert!(
            n <= syn_wire.len(),
            "SYN+ACK ({n} bytes) must never amplify a small unpadded SYN ({} bytes)",
            syn_wire.len()
        );

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn golden_rdpeudp_unpadded_syn_and_bare_ack_wire_bytes() {
        let syn = RdpeudpPacket {
            header: FecHeader {
                sn_source_ack: 0xFFFF_FFFF,
                receive_window_size: 256,
                flags: FLAG_SYN | FLAG_SYNEX,
            },
            syn_data: Some(SynData {
                initial_seq_num: 0x0102_0304,
                upstream_mtu: 1232,
                downstream_mtu: 1232,
            }),
            correlation_id: None,
            syn_ex: Some(SynDataEx {
                flags: RDPUDP_VERSION_INFO_VALID,
                udp_version: RDPUDP_PROTOCOL_VERSION_1,
            }),
            ack_vector: None,
            ack_of_acks: None,
            source_header: None,
            payload: Bytes::new(),
        };
        let syn_wire = syn.encode().unwrap();
        assert_eq!(
            syn_wire.as_ref(),
            &[
                0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0x10,
                0x01, // FEC header (sn_ack, win=256, SYN|SYNEX=0x1001)
                0x01, 0x02, 0x03, 0x04, 0x04, 0xD0, 0x04,
                0xD0, // SynData (isn, mtu=1232, mtu=1232)
                0x00, 0x01, 0x00, 0x01, // SynDataEx (VERSION_INFO_VALID, v1)
            ]
        );
        // Bare 8-byte Windows mstsc.exe handshake ACK wire format.
        let bare_ack = Bytes::from_static(&[0x12, 0x34, 0x56, 0x78, 0x01, 0x00, 0x00, 0x04]);
        let decoded = RdpeudpPacket::decode(bare_ack).unwrap();
        assert_eq!(decoded.header.sn_source_ack, 0x1234_5678);
        assert_eq!(decoded.header.receive_window_size, 256);
        assert_eq!(decoded.header.flags, FLAG_ACK);
        assert!(decoded.ack_vector.is_none());
    }

    proptest::proptest! {
        #[test]
        fn proptest_rdpeudp_decode_never_panics(
            raw in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..512),
        ) {
            let _ = RdpeudpPacket::decode(Bytes::from(raw));
        }

        #[test]
        fn proptest_rdpeudp_data_ack_packet_roundtrips(
            sn_source_ack in proptest::prelude::any::<u32>(),
            receive_window_size in proptest::prelude::any::<u16>(),
            raw_entries in proptest::collection::vec((proptest::prelude::any::<bool>(), 1u8..=63), 0..12),
            aoa in proptest::option::of(proptest::prelude::any::<u32>()),
            sn_coded in proptest::prelude::any::<u32>(),
            payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
        ) {
            let entries: Vec<AckVectorEntry> = raw_entries
                .into_iter()
                .map(|(received, count)| AckVectorEntry {
                    state: if received { ACK_STATE_RECEIVED } else { ACK_STATE_NOT_YET_RECEIVED },
                    count,
                })
                .collect();
            let mut flags = FLAG_ACK | FLAG_DATA;
            if aoa.is_some() {
                flags |= FLAG_AOA;
            }
            let pkt = RdpeudpPacket {
                header: FecHeader {
                    sn_source_ack,
                    receive_window_size,
                    flags,
                },
                syn_data: None,
                correlation_id: None,
                syn_ex: None,
                ack_vector: Some(entries),
                ack_of_acks: aoa,
                source_header: Some(SourcePayloadHeader {
                    sn_coded,
                    sn_source_start: sn_coded,
                }),
                payload: Bytes::from(payload),
            };
            let wire = pkt.encode().unwrap();
            let decoded = RdpeudpPacket::decode(wire).unwrap();
            proptest::prop_assert_eq!(decoded, pkt);
        }

        #[test]
        fn proptest_sequence_wraparound_ordering(
            base in proptest::prelude::any::<u32>(),
            delta in 0u32..=0x7FFF_FFFF,
        ) {
            let ahead = base.wrapping_add(delta);
            proptest::prop_assert!(sn_le(base, ahead));
            if delta > 0 && delta < 0x8000_0000 {
                proptest::prop_assert!(!sn_le(ahead, base));
            }
        }

        #[test]
        fn proptest_build_ack_vector_matches_received_bitmap(
            expected_sn in 1u64..=0x0001_0000_0000,
            mask in proptest::prelude::any::<u64>(),
        ) {
            let mut reorder = BTreeMap::new();
            let mut max_offset = 0u32;
            for bit in 1u32..=64 {
                if (mask >> bit.saturating_sub(1)) & 1 == 1 {
                    reorder.insert(expected_sn.saturating_add(u64::from(bit)), Bytes::new());
                    max_offset = bit;
                }
            }
            let highest = if max_offset == 0 {
                expected_sn.saturating_sub(1)
            } else {
                expected_sn.saturating_add(u64::from(max_offset))
            };
            let aoa = expected_sn.saturating_sub(1);
            let vec = build_ack_vector(expected_sn, highest, aoa, &reorder);
            let mut expanded = Vec::new();
            for entry in vec {
                for _ in 0..entry.count {
                    expanded.push(entry.state == ACK_STATE_RECEIVED);
                }
            }
            if max_offset == 0 {
                proptest::prop_assert!(expanded.is_empty());
            } else {
                // Descending from `expected_sn + max_offset` down to `expected_sn`.
                let total = usize::try_from(max_offset).unwrap().saturating_add(1);
                proptest::prop_assert_eq!(expanded.len(), total);
                proptest::prop_assert!(!expanded[total.saturating_sub(1)]);
                for offset in 1..=max_offset {
                    let expected_rec = (mask >> offset.saturating_sub(1)) & 1 == 1;
                    let idx = usize::try_from(max_offset.saturating_sub(offset)).unwrap();
                    proptest::prop_assert_eq!(expanded[idx], expected_rec);
                }
            }
        }
    }
}
