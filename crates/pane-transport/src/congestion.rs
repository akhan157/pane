//! QUIC congestion controller for an application-paced interactive stream.
//!
//! Cubic (quinn's default) starts at ~14 KB and refuses to grow while the application is idle,
//! which is most of the time for a desktop stream. The first large frame after a pause then needs
//! several round trips, and on a phone link a single random loss halves the window for seconds.
//!
//! `FlowController` already bounds how much video is outstanding, based on measured delivery rate
//! and queueing delay. This controller therefore only acts as a safety net: it starts with a window
//! big enough for a whole keyframe, treats isolated loss as noise, and backs off properly only when
//! loss is heavy or persistent.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory};

const INITIAL_WINDOW: u64 = 256 * 1024;
const MIN_WINDOW: u64 = 64 * 1024;
const MAX_WINDOW: u64 = 8 * 1024 * 1024;
/// Loss fraction below which loss is assumed to be radio noise, not congestion.
const NOISE_LOSS: f64 = 0.04;

#[derive(Debug, Default)]
pub struct InteractiveConfig;

impl ControllerFactory for InteractiveConfig {
    fn build(self: Arc<Self>, now: Instant, _mtu: u16) -> Box<dyn Controller> {
        Box::new(Interactive::new(now))
    }
}

#[derive(Debug, Clone)]
pub struct Interactive {
    window: u64,
    round_start: Instant,
    round_acked: u64,
    round_lost: u64,
    recovery_start: Option<Instant>,
}

impl Interactive {
    fn new(now: Instant) -> Self {
        Self {
            window: INITIAL_WINDOW,
            round_start: now,
            round_acked: 0,
            round_lost: 0,
            recovery_start: None,
        }
    }
}

impl Controller for Interactive {
    fn on_ack(
        &mut self,
        now: Instant,
        _sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.round_acked += bytes;
        if !app_limited {
            // Double per round trip while the window is what limits us.
            self.window = (self.window + bytes).min(MAX_WINDOW);
        }
        if now.saturating_duration_since(self.round_start)
            > rtt.get().max(Duration::from_millis(50))
        {
            self.round_start = now;
            self.round_acked = 0;
            self.round_lost = 0;
        }
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.round_lost += lost_bytes;
        if is_persistent_congestion {
            self.window = MIN_WINDOW;
            self.recovery_start = Some(now);
            return;
        }
        // At most one reduction per round trip.
        if self.recovery_start.is_some_and(|start| sent <= start) {
            return;
        }
        let total = (self.round_acked + self.round_lost).max(1);
        // A couple of packets from a short burst is not evidence of congestion.
        let meaningful = self.round_lost > 4 * 1400;
        if meaningful && self.round_lost as f64 / total as f64 > NOISE_LOSS {
            self.window = (self.window * 7 / 10).max(MIN_WINDOW);
            self.recovery_start = Some(now);
        }
    }

    fn on_mtu_update(&mut self, _new_mtu: u16) {}

    fn window(&self) -> u64 {
        self.window
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        INITIAL_WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_loss_is_noise_but_heavy_loss_backs_off() {
        let t0 = Instant::now();
        let mut c = Interactive::new(t0);
        c.on_congestion_event(t0, t0, false, 1400);
        assert_eq!(c.window(), INITIAL_WINDOW);
        c.on_congestion_event(t0, t0, false, 60_000);
        assert!(c.window() < INITIAL_WINDOW);
        let once = c.window();
        c.on_congestion_event(t0 + Duration::from_millis(1), t0, false, 60_000);
        assert_eq!(c.window(), once, "one reduction per round trip");
        c.on_congestion_event(t0, t0, true, 60_000);
        assert_eq!(c.window(), MIN_WINDOW);
    }
}
