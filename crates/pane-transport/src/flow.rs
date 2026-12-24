//! Adaptive flow control: how many frames and bytes may be outstanding, and how coarse a frame
//! must be to arrive in time.
//!
//! A fixed "2 frames in flight" window caps the frame rate at `2 / (RTT + decode)`: about 25 fps on
//! an 80 ms phone link, however fast the link is. This controller instead sizes the window to the
//! measured bandwidth-delay product plus a small slack, so the pipe stays full while frames queue
//! for no longer than [`QUEUE_SLACK_US`].
//!
//! Every acknowledgement carries the client's receive timestamp. The difference to our send time is
//! an unknown constant (clock offset plus propagation) plus the time spent queueing. The smallest
//! such difference seen recently for a frame's *first* packet reveals that constant, whatever the
//! frame's size and however unequal the two directions are. Modelling the path as a single queue
//! then gives queueing delay and bandwidth.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use pane_proto::FrameAck;

use crate::telemetry::NetworkPath;

/// How long a frame may wait behind earlier frames before we stop adding to the queue.
const QUEUE_SLACK_US: f64 = 14_000.0;
/// Seconds.
const FRAME_AIRTIME: f64 = 0.010;
const MIN_FRAMES: usize = 2;
const MAX_FRAMES: usize = 32;
const TARGET_FPS: f64 = 120.0;
/// Bandwidth samples need enough bytes to rise above timer and radio scheduling jitter.
const MIN_SAMPLE_BYTES: usize = 6_000;
const MIN_RATE: f64 = 60_000.0; // bytes/s, ~0.5 Mbit/s
const MAX_RATE: f64 = 60_000_000.0; // bytes/s, ~480 Mbit/s
/// Frames and acknowledgements travel reliably, so silence means a stalled link. Sending more into it
/// would only lengthen the stall; this merely guards against a client that forgets to acknowledge.
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
const BASELINE_WINDOW: Duration = Duration::from_secs(10);

/// What the encoder may currently do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkBudget {
    /// Frames that may be unacknowledged.
    pub max_frames: usize,
    /// No new frame is admitted while this many bytes are unacknowledged.
    pub max_bytes: usize,
    /// Estimated deliverable bytes per second.
    pub bytes_per_sec: f64,
    /// Size a frame should not exceed while things move, so that transmitting it adds at most
    /// [`FRAME_AIRTIME`] of latency.
    pub frame_bytes: usize,
    /// How long to wait before assuming an acknowledgement will never come.
    pub ack_timeout: Duration,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    at_us: i64,
    bytes: usize,
}

/// Minimum over a sliding time window, kept as two alternating buckets.
#[derive(Debug, Clone, Copy)]
struct WindowedMin {
    current: Option<f64>,
    previous: Option<f64>,
    bucket_start: Instant,
}

impl WindowedMin {
    fn new(now: Instant) -> Self {
        Self {
            current: None,
            previous: None,
            bucket_start: now,
        }
    }

    fn update(&mut self, value: f64, now: Instant) {
        if now.saturating_duration_since(self.bucket_start) > BASELINE_WINDOW {
            self.previous = self.current.take();
            self.bucket_start = now;
        }
        self.current = Some(self.current.map_or(value, |c| c.min(value)));
    }

    fn get(&self) -> Option<f64> {
        match (self.current, self.previous) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[derive(Debug)]
pub struct FlowController {
    epoch: Instant,
    path: NetworkPath,
    sent: BTreeMap<u64, Sent>,
    /// Client receive time minus our send time, for a first packet that did not have to wait.
    transit_us: WindowedMin,
    min_rtt_us: WindowedMin,
    min_decode_us: WindowedMin,
    last_rx_us: Option<f64>,
    rate_samples: VecDeque<f64>,
    rate: f64,
    queue_delay_us: f64,
}

impl FlowController {
    pub fn new(path: NetworkPath, now: Instant) -> Self {
        let rate = Self::initial_rate(&path);
        Self {
            epoch: now,
            path,
            sent: BTreeMap::new(),
            transit_us: WindowedMin::new(now),
            min_rtt_us: WindowedMin::new(now),
            min_decode_us: WindowedMin::new(now),
            last_rx_us: None,
            rate_samples: VecDeque::new(),
            rate,
            queue_delay_us: 0.0,
        }
    }

    /// Conservative starting points; the first few frames replace them with measurements.
    fn initial_rate(path: &NetworkPath) -> f64 {
        match path {
            NetworkPath::LanDirect => 2_500_000.0,
            NetworkPath::TailscaleDirect { .. } => 1_000_000.0,
            NetworkPath::TailscaleDerp { .. } => 400_000.0,
        }
    }

    pub fn path(&self) -> &NetworkPath {
        &self.path
    }

    /// The route changed (e.g. relay to direct): earlier delay and rate measurements are void.
    pub fn on_path_changed(&mut self, path: NetworkPath, now: Instant) {
        let sent = std::mem::take(&mut self.sent);
        let epoch = self.epoch;
        *self = Self::new(path, now);
        self.epoch = epoch;
        self.sent = sent;
    }

    /// Records the round trip of a link that is not carrying video yet.
    pub fn on_idle_rtt(&mut self, rtt: Duration, now: Instant) {
        self.min_rtt_us.update(rtt.as_micros() as f64, now);
    }

    pub fn on_sent(&mut self, frame_id: u64, bytes: usize, now: Instant) {
        while self.sent.len() >= 256 {
            self.sent.pop_first();
        }
        self.sent.insert(
            frame_id,
            Sent {
                at_us: self.us(now),
                bytes,
            },
        );
    }

    pub fn on_ack(&mut self, ack: &FrameAck, rtt: Duration, now: Instant) {
        self.min_rtt_us.update(rtt.as_micros() as f64, now);
        if !ack.dropped && ack.decode_us > 0 {
            self.min_decode_us.update(ack.decode_us as f64, now);
        }
        let Some(sent) = self.sent.remove(&ack.frame_id) else {
            return;
        };
        let rx = ack.client_rx_us as f64;
        let first = rx - ack.transfer_us as f64;
        self.transit_us.update(first - sent.at_us as f64, now);

        // Single-server queue, on the client's clock: this frame started being served when it
        // reached the bottleneck or when the previous frame finished, whichever is later.
        let reached = sent.at_us as f64 + self.transit_us.get().unwrap_or(0.0);
        let started = self.last_rx_us.map_or(reached, |prev| prev.max(reached));
        // A frame that overtook an earlier one (which lost a packet) says nothing about bandwidth.
        let in_order = self.last_rx_us.is_none_or(|prev| rx > prev);
        if in_order && sent.bytes >= MIN_SAMPLE_BYTES {
            // Anything under 200 us is "faster than we can measure".
            let service = (rx - started).max(200.0);
            let sample = (sent.bytes as f64 * 1e6 / service).clamp(MIN_RATE, MAX_RATE);
            self.rate_samples.push_back(sample);
            if self.rate_samples.len() > 9 {
                self.rate_samples.pop_front();
            }
            self.rate = median(&self.rate_samples);
        }
        let waited = (first - reached).clamp(0.0, 200_000.0);
        self.queue_delay_us = 0.7 * self.queue_delay_us + 0.3 * waited;
        self.last_rx_us = Some(self.last_rx_us.map_or(rx, |prev| prev.max(rx)));
    }

    /// Forgets outstanding frames, e.g. after a pause or stream restart.
    pub fn clear_in_flight(&mut self) {
        self.sent.clear();
        self.last_rx_us = None;
    }

    pub fn queue_delay(&self) -> Duration {
        Duration::from_micros(self.queue_delay_us as u64)
    }

    pub fn budget(&self) -> LinkBudget {
        let rtt = self.min_rtt_us.get().unwrap_or(20_000.0);
        let decode = self.min_decode_us.get().unwrap_or(6_000.0).min(40_000.0);
        // Time from handing a frame to the network until its ACK returns, with no queueing.
        let loop_us = rtt + decode + QUEUE_SLACK_US;
        // Persistent queueing means the estimate is optimistic; use less of it.
        let headroom = if self.queue_delay_us > 2.0 * QUEUE_SLACK_US {
            0.7
        } else {
            0.9
        };
        let rate = (self.rate * headroom).max(MIN_RATE);
        LinkBudget {
            max_frames: ((loop_us / 1e6 * TARGET_FPS).ceil() as usize + 1)
                .clamp(MIN_FRAMES, MAX_FRAMES),
            max_bytes: ((rate * loop_us / 1e6) as usize).max(8_000),
            bytes_per_sec: rate,
            frame_bytes: ((rate * FRAME_AIRTIME) as usize).max(2_500),
            ack_timeout: ACK_TIMEOUT,
        }
    }

    fn us(&self, now: Instant) -> i64 {
        now.saturating_duration_since(self.epoch).as_micros() as i64
    }
}

fn median(samples: &VecDeque<f64>) -> f64 {
    let mut v: Vec<f64> = samples.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulates a FIFO link and a sender that obeys the budget; returns (fps, p95 queueing in ms,
    /// final rate estimate).
    fn simulate(rate: f64, one_way_ms: f64, decode_ms: f64, frame: usize) -> (f64, f64, f64) {
        let t0 = Instant::now();
        let at = |us: f64| t0 + Duration::from_micros(us as u64);
        let mut fc = FlowController::new(
            NetworkPath::TailscaleDirect {
                endpoint: String::new(),
            },
            t0,
        );
        let clock_offset = 5_000_000.0;
        let mut link_free = 0.0f64;
        let mut outstanding: VecDeque<(f64, u64, FrameAck, f64)> = VecDeque::new();
        let mut waits = Vec::new();
        let (mut now, mut id, mut bytes_out, mut delivered) = (0.0f64, 0u64, 0usize, 0u32);
        let rtt = Duration::from_micros((2.0 * one_way_ms * 1000.0) as u64);
        while now < 6e6 {
            while outstanding.front().is_some_and(|(t, ..)| *t <= now) {
                let (_, _, ack, wait) = outstanding.pop_front().unwrap();
                bytes_out -= frame;
                fc.on_ack(&ack, rtt, at(now));
                if now > 3e6 {
                    waits.push(wait);
                    delivered += 1;
                }
            }
            let b = fc.budget();
            let fps_tick = (now / 8_333.0).fract() < 0.03;
            if fps_tick && outstanding.len() < b.max_frames && (bytes_out < b.max_bytes) {
                id += 1;
                fc.on_sent(id, frame, at(now));
                let arrive_q = now + one_way_ms * 1000.0;
                let start = link_free.max(arrive_q);
                let rx = start + frame as f64 / rate * 1e6;
                link_free = rx;
                outstanding.push_back((
                    rx + decode_ms * 1000.0 + one_way_ms * 1000.0,
                    id,
                    FrameAck {
                        session_epoch: 1,
                        frame_id: id,
                        decode_us: (decode_ms * 1000.0) as u32,
                        client_rx_us: (rx + clock_offset) as u64,
                        transfer_us: (rx - start) as u32,
                        dropped: false,
                    },
                    (start - arrive_q) / 1000.0,
                ));
                bytes_out += frame;
            }
            now += 250.0;
        }
        waits.sort_by(f64::total_cmp);
        let p95 = waits[waits.len() * 95 / 100];
        (delivered as f64 / 3.0, p95, fc.rate)
    }

    #[test]
    fn long_fat_link_is_not_capped_at_two_frames() {
        // 80 ms RTT, 40 Mbit/s: the old fixed window managed ~23 fps here.
        let (fps, p95, rate) = simulate(5_000_000.0, 40.0, 6.0, 20_000);
        assert!(fps > 90.0, "fps={fps}");
        assert!(p95 < 20.0, "queue p95={p95} ms");
        assert!((rate / 5_000_000.0 - 1.0).abs() < 0.25, "rate={rate}");
    }

    #[test]
    fn slow_link_does_not_build_a_queue() {
        // 60 ms RTT, 4 Mbit/s with frames sized to ~1/60 s of link time.
        let (fps, p95, rate) = simulate(500_000.0, 30.0, 6.0, 7_500);
        assert!(fps > 45.0, "fps={fps}");
        assert!(p95 < 45.0, "queue p95={p95} ms");
        assert!((rate / 500_000.0 - 1.0).abs() < 0.3, "rate={rate}");
    }

    #[test]
    fn lan_keeps_a_short_window() {
        let fc = FlowController::new(NetworkPath::LanDirect, Instant::now());
        let b = fc.budget();
        assert!(b.max_frames <= 6);
        assert!(b.frame_bytes > 20_000);
    }

    #[test]
    fn dropped_and_unknown_acks_are_harmless() {
        let t0 = Instant::now();
        let mut fc = FlowController::new(NetworkPath::LanDirect, t0);
        let before = fc.budget();
        fc.on_ack(
            &FrameAck {
                session_epoch: 1,
                frame_id: 77,
                decode_us: 0,
                client_rx_us: 0,
                transfer_us: 0,
                dropped: true,
            },
            Duration::from_millis(20),
            t0,
        );
        assert_eq!(fc.budget().bytes_per_sec, before.bytes_per_sec);
    }
}
