//! Server-side auto-detect (RTT measurement) per [MS-RDPBCGR 2.2.14].
//!
//! The server periodically sends RTT Measure Request PDUs and records the
//! round-trip time from the client's response. Results are exposed via
//! [`AutoDetectManager::snapshot()`].
//!
//! [MS-RDPBCGR 2.2.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dc672839-4f4e-40b1-a71c-cd6a959baa38

use std::collections::VecDeque;
use std::time::Instant;

use ironrdp_pdu::rdp::autodetect::{AutoDetectRequest, AutoDetectResponse, NETCHAR_RESULT_RTT};

/// Number of RTT samples to retain for averaging.
const RTT_WINDOW_SIZE: usize = 8;

/// Minimum bytes received during a continuous bandwidth window (`16 KiB`) before trusting
/// the sample as a real throughput measurement (avoids reporting idle screen silence as low kbps).
const MIN_BANDWIDTH_SAMPLE_BYTES: u32 = 16 * 1024;

/// Probes older than this are discarded as unresponsive.
pub(crate) const RTT_PROBE_MAX_AGE: core::time::Duration = core::time::Duration::from_secs(30);

/// Server-side auto-detect state machine.
///
/// Tracks outstanding RTT and continuous bandwidth probes, computes round-trip
/// and throughput statistics from client responses, and builds
/// `NetworkCharacteristicsResult` PDUs so clients (such as Windows `mstsc.exe`)
/// display live connection quality in the connection bar.
pub struct AutoDetectManager {
    next_sequence: u16,
    pending_probes: Vec<(u16, Instant)>,
    rtt_samples: VecDeque<u32>,
    base_rtt_ms: Option<u32>,
    bandwidth_kbps: Option<u32>,
    pending_bw_seq: Option<u16>,
}

impl AutoDetectManager {
    pub fn new() -> Self {
        Self {
            next_sequence: 0,
            pending_probes: Vec::new(),
            rtt_samples: VecDeque::with_capacity(RTT_WINDOW_SIZE),
            base_rtt_ms: None,
            bandwidth_kbps: None,
            pending_bw_seq: None,
        }
    }

    fn alloc_seq(&mut self) -> u16 {
        let seq = self.next_sequence;
        self.next_sequence = seq.wrapping_add(1);
        seq
    }

    /// Generate an RTT Measure Request PDU for continuous detection.
    pub fn send_rtt_request(&mut self) -> AutoDetectRequest {
        let seq = self.alloc_seq();
        self.pending_probes.push((seq, Instant::now()));
        AutoDetectRequest::rtt_continuous(seq)
    }

    /// Generate a continuous Bandwidth Measure Start PDU (`0x0014`), recording its sequence number
    /// for the matching [`send_bandwidth_stop`](Self::send_bandwidth_stop) call.
    pub fn send_bandwidth_start(&mut self) -> AutoDetectRequest {
        let seq = self.alloc_seq();
        self.pending_bw_seq = Some(seq);
        AutoDetectRequest::bw_start_continuous(seq)
    }

    /// Generate the matching continuous Bandwidth Measure Stop PDU (`0x0429`) if a measurement
    /// window is currently open.
    pub fn send_bandwidth_stop(&mut self) -> Option<AutoDetectRequest> {
        let seq = self.pending_bw_seq.take()?;
        Some(AutoDetectRequest::bw_stop_continuous(seq))
    }

    /// Process an Auto-Detect Response from the client (RTT, bandwidth results, or netchar sync).
    ///
    /// Returns the measured RTT in milliseconds when an RTT response matched an outstanding probe,
    /// or `None` otherwise (bandwidth/sync responses still update internal network metrics).
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "RTT in ms fits in u32 for any plausible network latency"
    )]
    pub fn handle_response(&mut self, response: &AutoDetectResponse) -> Option<u32> {
        match response {
            AutoDetectResponse::RttResponse { sequence_number } => {
                let idx = self.pending_probes.iter().position(|(s, _)| *s == *sequence_number)?;
                let (_, sent_at) = self.pending_probes.remove(idx);

                let rtt_ms = sent_at.elapsed().as_millis() as u32;

                if self.rtt_samples.len() >= RTT_WINDOW_SIZE {
                    self.rtt_samples.pop_front();
                }
                self.rtt_samples.push_back(rtt_ms);
                self.base_rtt_ms = Some(self.base_rtt_ms.map_or(rtt_ms, |base| base.min(rtt_ms)));

                Some(rtt_ms)
            }
            AutoDetectResponse::BandwidthMeasureResults {
                time_delta_ms,
                byte_count,
                ..
            } => {
                if *byte_count >= MIN_BANDWIDTH_SAMPLE_BYTES {
                    let delta_ms = u64::from((*time_delta_ms).max(1));
                    let kbps = (u64::from(*byte_count).saturating_mul(8) / delta_ms).min(u64::from(u32::MAX)) as u32;
                    if kbps > 0 {
                        self.bandwidth_kbps = Some(kbps);
                    }
                }
                None
            }
            AutoDetectResponse::NetworkCharacteristicsSync {
                bandwidth_kbps, rtt_ms, ..
            } => {
                if *bandwidth_kbps > 0 {
                    self.bandwidth_kbps = Some(*bandwidth_kbps);
                }
                if self.rtt_samples.is_empty() {
                    self.rtt_samples.push_back(*rtt_ms);
                    self.base_rtt_ms = Some(*rtt_ms);
                }
                None
            }
        }
    }

    /// Build a server-to-client `NetworkCharacteristicsResult` PDU from the latest measurements.
    ///
    /// Emits `NETCHAR_RESULT_ALL` (`0x08C0`) when bandwidth has been measured from real session
    /// traffic, or `NETCHAR_RESULT_RTT` (`0x0840`) when only RTT samples are available.
    pub fn build_netchar_result(&mut self) -> Option<AutoDetectRequest> {
        let snap = self.snapshot()?;
        let base_rtt_ms = self.base_rtt_ms.unwrap_or(snap.min_ms);
        let seq = self.alloc_seq();
        if let Some(bw_kbps) = self.bandwidth_kbps {
            Some(AutoDetectRequest::netchar_result(seq, base_rtt_ms, bw_kbps, snap.avg_ms))
        } else {
            Some(AutoDetectRequest::NetworkCharacteristicsResult {
                sequence_number: seq,
                request_type: NETCHAR_RESULT_RTT,
                base_rtt_ms: Some(base_rtt_ms),
                bandwidth_kbps: None,
                average_rtt_ms: snap.avg_ms,
            })
        }
    }

    /// Returns the most recently measured bandwidth in kilobits per second, if any.
    pub fn bandwidth_kbps(&self) -> Option<u32> {
        self.bandwidth_kbps
    }

    /// Get current RTT statistics, or `None` if no measurements yet.
    pub fn snapshot(&self) -> Option<RttSnapshot> {
        if self.rtt_samples.is_empty() {
            return None;
        }

        let min = *self.rtt_samples.iter().min().unwrap_or(&0);
        let max = *self.rtt_samples.iter().max().unwrap_or(&0);
        let sum: u64 = self.rtt_samples.iter().map(|&v| u64::from(v)).sum();
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            reason = "average of u32 samples fits in u32"
        )]
        let avg = (sum / self.rtt_samples.len() as u64) as u32;

        Some(RttSnapshot {
            min_ms: min,
            max_ms: max,
            avg_ms: avg,
            sample_count: self.rtt_samples.len(),
        })
    }

    /// Number of outstanding probes awaiting response.
    pub fn pending_count(&self) -> usize {
        self.pending_probes.len()
    }

    /// Discard probes older than the given threshold to prevent unbounded growth.
    pub fn expire_stale_probes(&mut self, max_age: core::time::Duration) {
        self.pending_probes.retain(|(_, sent_at)| sent_at.elapsed() < max_age);
    }
}

impl Default for AutoDetectManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of RTT measurement results.
#[derive(Debug, Clone, Copy)]
pub struct RttSnapshot {
    /// Minimum observed RTT in milliseconds.
    pub min_ms: u32,
    /// Maximum observed RTT in milliseconds.
    pub max_ms: u32,
    /// Average RTT in milliseconds over the sample window.
    pub avg_ms: u32,
    /// Number of samples in the current window.
    pub sample_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtt_request_increments_sequence() {
        let mut mgr = AutoDetectManager::new();
        let req1 = mgr.send_rtt_request();
        let req2 = mgr.send_rtt_request();
        assert_eq!(req1.sequence_number(), 0);
        assert_eq!(req2.sequence_number(), 1);
        assert_eq!(mgr.pending_count(), 2);
    }

    #[test]
    fn rtt_response_computes_latency() {
        let mut mgr = AutoDetectManager::new();
        let req = mgr.send_rtt_request();

        let response = AutoDetectResponse::RttResponse {
            sequence_number: req.sequence_number(),
        };
        let rtt = mgr.handle_response(&response);
        assert!(rtt.is_some(), "should match the outstanding probe");
        assert_eq!(mgr.pending_count(), 0);
    }

    #[test]
    fn unknown_sequence_returns_none() {
        let mut mgr = AutoDetectManager::new();
        let _ = mgr.send_rtt_request();

        let response = AutoDetectResponse::RttResponse { sequence_number: 999 };
        assert!(mgr.handle_response(&response).is_none());
        assert_eq!(mgr.pending_count(), 1, "original probe should remain");
    }

    #[test]
    fn snapshot_returns_none_without_data() {
        let mgr = AutoDetectManager::new();
        assert!(mgr.snapshot().is_none());
    }

    #[test]
    fn snapshot_reflects_measurements() {
        let mut mgr = AutoDetectManager::new();

        for _ in 0..3 {
            let req = mgr.send_rtt_request();
            let response = AutoDetectResponse::RttResponse {
                sequence_number: req.sequence_number(),
            };
            let _ = mgr.handle_response(&response);
        }

        let snap = mgr.snapshot().expect("should have data after 3 measurements");
        assert_eq!(snap.sample_count, 3);
        assert!(snap.avg_ms < 100);
    }

    #[test]
    fn sequence_number_wraps() {
        let mut mgr = AutoDetectManager::new();
        mgr.next_sequence = u16::MAX;
        let req = mgr.send_rtt_request();
        assert_eq!(req.sequence_number(), u16::MAX);

        let req2 = mgr.send_rtt_request();
        assert_eq!(req2.sequence_number(), 0, "should wrap around");
    }

    #[test]
    fn stale_probe_expiry() {
        let mut mgr = AutoDetectManager::new();
        let _ = mgr.send_rtt_request();
        assert_eq!(mgr.pending_count(), 1);

        mgr.expire_stale_probes(core::time::Duration::ZERO);
        assert_eq!(mgr.pending_count(), 0);
    }

    #[test]
    fn netchar_result_transitions_from_rtt_only_to_full_and_ignores_idle_bandwidth() {
        let mut mgr = AutoDetectManager::new();
        assert!(mgr.build_netchar_result().is_none());

        // Complete one RTT measurement -> build_netchar_result emits NETCHAR_RESULT_RTT (0x0840).
        let rtt_req = mgr.send_rtt_request();
        let _ = mgr.handle_response(&AutoDetectResponse::RttResponse {
            sequence_number: rtt_req.sequence_number(),
        });
        let rtt_only = mgr.build_netchar_result().expect("RTT netchar result");
        match rtt_only {
            AutoDetectRequest::NetworkCharacteristicsResult {
                request_type,
                base_rtt_ms,
                bandwidth_kbps,
                ..
            } => {
                assert_eq!(request_type, NETCHAR_RESULT_RTT);
                assert!(base_rtt_ms.is_some());
                assert!(bandwidth_kbps.is_none());
            }
            other => panic!("expected NetworkCharacteristicsResult, got {other:?}"),
        }

        // Start/stop bandwidth probe must pair sequence numbers and reject idle (< 16 KiB) samples.
        let bw_start = mgr.send_bandwidth_start();
        let bw_stop = mgr.send_bandwidth_stop().expect("matching stop");
        assert_eq!(bw_start.sequence_number(), bw_stop.sequence_number());
        assert!(mgr.send_bandwidth_stop().is_none());

        let _ = mgr.handle_response(&AutoDetectResponse::BandwidthMeasureResults {
            sequence_number: bw_start.sequence_number(),
            response_type: 0x000B,
            time_delta_ms: 1500,
            byte_count: 512, // idle keepalive traffic -> must be ignored
        });
        assert!(mgr.bandwidth_kbps().is_none());

        // Real burst (>= 16 KiB): 250_000 bytes in 20 ms = 100_000 kbps (100 Mbps).
        let _ = mgr.handle_response(&AutoDetectResponse::BandwidthMeasureResults {
            sequence_number: bw_start.sequence_number(),
            response_type: 0x000B,
            time_delta_ms: 20,
            byte_count: 250_000,
        });
        assert_eq!(mgr.bandwidth_kbps(), Some(100_000));

        let full = mgr.build_netchar_result().expect("full netchar result");
        match full {
            AutoDetectRequest::NetworkCharacteristicsResult {
                request_type,
                base_rtt_ms,
                bandwidth_kbps,
                ..
            } => {
                assert_eq!(request_type, ironrdp_pdu::rdp::autodetect::NETCHAR_RESULT_ALL);
                assert!(base_rtt_ms.is_some());
                assert_eq!(bandwidth_kbps, Some(100_000));
            }
            other => panic!("expected NetworkCharacteristicsResult, got {other:?}"),
        }
    }

    #[test]
    fn netchar_sync_seeds_initial_metrics() {
        let mut mgr = AutoDetectManager::new();
        let _ = mgr.handle_response(&AutoDetectResponse::NetworkCharacteristicsSync {
            sequence_number: 1,
            bandwidth_kbps: 50_000,
            rtt_ms: 12,
        });
        assert_eq!(mgr.bandwidth_kbps(), Some(50_000));
        let snap = mgr.snapshot().expect("seeded RTT snapshot");
        assert_eq!(snap.avg_ms, 12);
        assert_eq!(snap.min_ms, 12);
    }
}
