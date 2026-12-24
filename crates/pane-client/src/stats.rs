//! Numbers for the on-screen statistics and the benchmark. Collected cheaply, computed on demand.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pane_proto::{FrameAck, VideoFrameHeader};

const WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub rtt_us: u32,
    pub fps: f32,
    pub kbps: u32,
    /// Medians over the last second of activity.
    pub encode_us: u32,
    pub decode_us: u32,
    /// Estimated time from the PC drawing a frame to the phone having decoded it.
    pub latency_us: u32,
    pub relayed: bool,
}

struct Sample {
    at: Instant,
    bytes: u32,
    encode_us: u32,
    decode_us: u32,
    /// Transit time beyond the fastest frame seen, i.e. time spent queueing.
    queued_us: u32,
}

#[derive(Default)]
struct Inner {
    recent: VecDeque<Sample>,
    /// Smallest `received - sent`, across two unsynchronized clocks.
    fastest: Option<(Instant, i64)>,
    relayed: bool,
}

#[derive(Default)]
pub struct StatsTracker {
    inner: Mutex<Inner>,
}

impl StatsTracker {
    pub fn on_decoded(&self, header: &VideoFrameHeader, ack: &FrameAck, now: Instant) {
        let mut s = self.inner.lock().unwrap();
        let transit = ack.client_rx_us as i64 - header.encode_done_us as i64;
        let fastest = match s.fastest {
            // Clocks drift apart, so a minimum does not stay valid forever.
            Some((at, v)) if v <= transit && now.duration_since(at) < Duration::from_secs(30) => v,
            _ => {
                s.fastest = Some((now, transit));
                transit
            }
        };
        s.recent.push_back(Sample {
            at: now,
            bytes: header.payload_len,
            encode_us: header.encode_done_us.saturating_sub(header.capture_us) as u32,
            decode_us: ack.decode_us,
            queued_us: (transit - fastest).clamp(0, 10_000_000) as u32,
        });
        while s.recent.len() > 512 {
            s.recent.pop_front();
        }
    }

    pub fn set_relayed(&self, relayed: bool) {
        self.inner.lock().unwrap().relayed = relayed;
    }

    pub fn snapshot(&self, rtt: Duration, now: Instant) -> Stats {
        let mut s = self.inner.lock().unwrap();
        let window: Vec<&Sample> = s
            .recent
            .iter()
            .filter(|x| now.duration_since(x.at) <= WINDOW)
            .collect();
        let fps = window.len() as f32;
        let kbps = (window.iter().map(|x| x.bytes as u64).sum::<u64>() * 8 / 1000) as u32;
        // On a still screen, keep showing the latest known timings rather than zeros.
        let timing: Vec<&Sample> = if window.is_empty() {
            s.recent.back().into_iter().collect()
        } else {
            window
        };
        let median = |f: fn(&Sample) -> u32| {
            let mut v: Vec<u32> = timing.iter().map(|x| f(x)).collect();
            v.sort_unstable();
            v.get(v.len() / 2).copied().unwrap_or(0)
        };
        let rtt_us = rtt.as_micros().min(u32::MAX as u128) as u32;
        let (encode_us, decode_us) = (median(|x| x.encode_us), median(|x| x.decode_us));
        let stats = Stats {
            rtt_us,
            fps,
            kbps,
            encode_us,
            decode_us,
            latency_us: encode_us + decode_us + median(|x| x.queued_us) + rtt_us / 2,
            relayed: s.relayed,
        };
        let last = s.recent.pop_back();
        s.recent.retain(|x| now.duration_since(x.at) <= WINDOW);
        s.recent.extend(last);
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pane_proto::FrameKind;

    #[test]
    fn idle_screen_reports_zero_fps_but_keeps_latency() {
        let t = StatsTracker::default();
        let t0 = Instant::now();
        for i in 0..10u64 {
            let header = VideoFrameHeader {
                session_epoch: 1,
                frame_id: i,
                reference_frame_id: 0,
                kind: FrameKind::Delta,
                last_input_seq: 0,
                capture_us: 1_000_000 + i * 16_000,
                encode_done_us: 1_004_000 + i * 16_000,
                payload_len: 10_000,
                damage: vec![],
            };
            let ack = FrameAck {
                session_epoch: 1,
                frame_id: i,
                decode_us: 6_000,
                // The phone's clock is unrelated; every frame takes the same time.
                client_rx_us: 50_000 + i * 16_000,
                transfer_us: 0,
                dropped: false,
            };
            t.on_decoded(&header, &ack, t0);
        }
        let s = t.snapshot(Duration::from_millis(20), t0);
        assert_eq!((s.fps, s.kbps), (10.0, 800));
        assert_eq!(s.latency_us, 4_000 + 6_000 + 10_000);
        let idle = t.snapshot(Duration::from_millis(20), t0 + Duration::from_secs(5));
        assert_eq!((idle.fps, idle.kbps), (0.0, 0));
        assert_eq!(idle.latency_us, 20_000);
    }
}
