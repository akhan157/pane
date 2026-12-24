use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::flow::LinkBudget;
use pane_proto::{FrameAck, FrameKind, VideoFrameHeader};

/// Classified network transport path to the connected client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPath {
    /// Direct LAN (Ethernet/Wi-Fi).
    LanDirect,
    /// Direct peer-to-peer UDP over Tailscale WireGuard.
    TailscaleDirect { endpoint: String },
    /// Relayed over a Tailscale DERP server (TCP relay — higher latency & tighter bandwidth).
    TailscaleDerp { relay: String },
}

impl NetworkPath {
    pub fn is_relayed(&self) -> bool {
        matches!(self, NetworkPath::TailscaleDerp { .. })
    }

    /// Racing unreliable datagrams helps over direct UDP (LAN / Tailscale direct) but adds
    /// wasted overhead when Tailscale tunnels traffic over a DERP TCP relay.
    pub fn may_lose_packets(&self) -> bool {
        !self.is_relayed()
    }

    pub fn label(&self) -> String {
        match self {
            NetworkPath::LanDirect => "LAN direct".to_string(),
            NetworkPath::TailscaleDirect { endpoint } => {
                format!("Tailscale direct ({endpoint})")
            }
            NetworkPath::TailscaleDerp { relay } => {
                if relay.is_empty() {
                    "Tailscale DERP relay".to_string()
                } else {
                    format!("Tailscale DERP relay ({relay})")
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct SentFrameRecord {
    encode_us: u64,
    sent_at: Instant,
    _payload_bytes: usize,
    _kind: FrameKind,
}

/// Snapshot of host-side per-frame latency & throughput telemetry.
#[derive(Debug, Clone)]
pub struct TelemetrySnapshot {
    pub frames_sent: u64,
    pub frames_acked: u64,
    pub frames_skipped_pacer: u64,
    pub datagram_races_sent: u64,
    pub bytes_sent: u64,
    pub in_flight: usize,
    pub recent_fps: f32,
    pub last_encode_us: u64,
    pub ewma_encode_us: u64,
    pub last_decode_us: u32,
    pub ewma_decode_us: u32,
    pub quic_rtt_us: u64,
    pub min_rtt_us: u64,
    pub ewma_e2e_us: u64,
    pub path_label: String,
    pub target_kbps: u32,
}

/// Tracks per-frame encode/network/decode latency and event-driven FPS.
#[derive(Debug)]
pub struct FrameTelemetry {
    pending: HashMap<u64, SentFrameRecord>,
    recent_sends: VecDeque<Instant>,
    pub frames_sent: u64,
    pub frames_acked: u64,
    pub frames_skipped_pacer: u64,
    pub datagram_races_sent: u64,
    pub bytes_sent: u64,
    pub last_encode_us: u64,
    ewma_encode_us: f64,
    pub last_decode_us: u32,
    ewma_decode_us: f64,
    pub last_e2e_us: u64,
    ewma_e2e_us: f64,
    min_rtt_us: Option<u64>,
}

impl Default for FrameTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTelemetry {
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            recent_sends: VecDeque::new(),
            frames_sent: 0,
            frames_acked: 0,
            frames_skipped_pacer: 0,
            datagram_races_sent: 0,
            bytes_sent: 0,
            last_encode_us: 0,
            ewma_encode_us: 0.0,
            last_decode_us: 0,
            ewma_decode_us: 0.0,
            last_e2e_us: 0,
            ewma_e2e_us: 0.0,
            min_rtt_us: None,
        }
    }

    pub fn record_sent(
        &mut self,
        header: &VideoFrameHeader,
        bytes_sent: usize,
        repair_packets: usize,
        now: Instant,
    ) {
        let encode_us = header.encode_done_us.saturating_sub(header.capture_us);
        self.frames_sent = self.frames_sent.saturating_add(1);
        self.bytes_sent = self.bytes_sent.saturating_add(bytes_sent as u64);
        if repair_packets > 0 {
            self.datagram_races_sent = self.datagram_races_sent.saturating_add(1);
        }
        self.last_encode_us = encode_us;
        self.ewma_encode_us = ewma(self.ewma_encode_us, encode_us as f64);

        self.recent_sends.push_back(now);
        self.prune_fps_window(now);

        // Keep pending map bounded even if client drops ACKs across a pause/reset
        if self.pending.len() >= 64
            && let Some(&oldest) = self.pending.keys().min()
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(
            header.frame_id,
            SentFrameRecord {
                encode_us,
                sent_at: now,
                _payload_bytes: bytes_sent,
                _kind: header.kind,
            },
        );
    }

    pub fn record_ack(&mut self, ack: &FrameAck, quic_rtt: Duration, now: Instant) {
        self.frames_acked = self.frames_acked.saturating_add(1);
        self.last_decode_us = ack.decode_us;
        self.ewma_decode_us = ewma(self.ewma_decode_us, ack.decode_us as f64);

        let rtt_us = quic_rtt.as_micros() as u64;
        if rtt_us > 0 {
            self.min_rtt_us = Some(match self.min_rtt_us {
                Some(prev) => prev.min(rtt_us),
                None => rtt_us,
            });
        }

        if let Some(sent) = self.pending.remove(&ack.frame_id) {
            let roundtrip_us = now.saturating_duration_since(sent.sent_at).as_micros() as u64;
            // Approximate one-way capture -> decode completion:
            // encode_us + one-way network (roundtrip - decode)/2 + decode_us
            let net_rt_us = roundtrip_us.saturating_sub(ack.decode_us as u64);
            let e2e_us = sent.encode_us + (net_rt_us / 2) + ack.decode_us as u64;
            tracing::trace!(
                target: "pane_frames",
                rtt_us,
                encode_us = sent.encode_us,
                roundtrip_us,
                decode_us = ack.decode_us,
                transfer_us = ack.transfer_us,
                dropped = ack.dropped,
                "frame"
            );
            self.last_e2e_us = e2e_us;
            self.ewma_e2e_us = ewma(self.ewma_e2e_us, e2e_us as f64);
        }
    }

    pub fn record_pacer_skip(&mut self) {
        self.frames_skipped_pacer = self.frames_skipped_pacer.saturating_add(1);
    }

    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }

    /// True event-driven FPS over the trailing 1-second window (0.0 when static/idle).
    pub fn recent_fps(&mut self, now: Instant) -> f32 {
        self.prune_fps_window(now);
        self.recent_sends.len() as f32
    }

    fn prune_fps_window(&mut self, now: Instant) {
        let cutoff = now.checked_sub(Duration::from_secs(1));
        if let Some(cutoff) = cutoff {
            while let Some(&front) = self.recent_sends.front() {
                if front < cutoff {
                    self.recent_sends.pop_front();
                } else {
                    break;
                }
            }
        }
    }

    pub fn snapshot(
        &mut self,
        now: Instant,
        quic_rtt: Duration,
        in_flight: usize,
        budget: &LinkBudget,
        path: &NetworkPath,
    ) -> TelemetrySnapshot {
        let fps = self.recent_fps(now);
        TelemetrySnapshot {
            frames_sent: self.frames_sent,
            frames_acked: self.frames_acked,
            frames_skipped_pacer: self.frames_skipped_pacer,
            datagram_races_sent: self.datagram_races_sent,
            bytes_sent: self.bytes_sent,
            in_flight,
            recent_fps: fps,
            last_encode_us: self.last_encode_us,
            ewma_encode_us: self.ewma_encode_us.round() as u64,
            last_decode_us: self.last_decode_us,
            ewma_decode_us: self.ewma_decode_us.round() as u32,
            quic_rtt_us: quic_rtt.as_micros() as u64,
            min_rtt_us: self.min_rtt_us.unwrap_or(quic_rtt.as_micros() as u64),
            ewma_e2e_us: self.ewma_e2e_us.round() as u64,
            path_label: path.label(),
            target_kbps: (budget.bytes_per_sec * 8.0 / 1000.0) as u32,
        }
    }
}

fn ewma(prev: f64, sample: f64) -> f64 {
    if prev == 0.0 {
        sample
    } else {
        0.75 * prev + 0.25 * sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_tracks_zero_fps_idle_and_latencies() {
        let mut tel = FrameTelemetry::new();
        let t0 = Instant::now();
        assert_eq!(tel.recent_fps(t0), 0.0);

        let hdr = VideoFrameHeader {
            session_epoch: 1,
            frame_id: 10,
            reference_frame_id: 0,
            kind: FrameKind::Keyframe,
            last_input_seq: 1,
            capture_us: 10_000,
            encode_done_us: 12_500,
            payload_len: 1200,
            damage: vec![],
        };
        tel.record_sent(&hdr, 1250, 1, t0);
        assert_eq!(tel.frames_sent, 1);
        assert_eq!(tel.datagram_races_sent, 1);
        assert_eq!(tel.last_encode_us, 2_500);
        assert_eq!(tel.recent_fps(t0), 1.0);

        tel.record_ack(
            &FrameAck {
                session_epoch: 1,
                frame_id: 10,
                decode_us: 1_800,
                client_rx_us: 16_000,
                transfer_us: 0,
                dropped: false,
            },
            Duration::from_millis(3),
            t0 + Duration::from_millis(6),
        );
        assert_eq!(tel.frames_acked, 1);
        assert_eq!(tel.last_decode_us, 1_800);
        assert!(tel.last_e2e_us >= 2_500 + 1_800);

        // After > 1s with no frames, FPS drops back to 0.0
        assert_eq!(tel.recent_fps(t0 + Duration::from_millis(1200)), 0.0);
    }
}
