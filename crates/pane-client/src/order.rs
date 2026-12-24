//! Puts video frames back into decoding order.
//!
//! Every frame arrives on its own QUIC stream, possibly raced by datagrams, so frames can arrive
//! out of order or twice. A frame may only be decoded after the frame it refers to; decoding it
//! earlier would smear errors across the picture until the next keyframe.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use pane_proto::{FrameKind, VideoFrameHeader};

/// Streams are reliable, so a gap normally fills by itself after a retransmission. Past this a
/// fresh keyframe is the quicker way out.
const GAP_PATIENCE: Duration = Duration::from_millis(700);
const MAX_HELD: usize = 64;

/// When a frame's first and last packets arrived, on the client's clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Arrival {
    pub first_us: u64,
    pub last_us: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub arrival: Arrival,
}

/// What to do now, in this order.
#[derive(Debug, Default, PartialEq)]
pub struct Ready {
    /// Useless frames, still to be acknowledged (as dropped).
    pub discard: Vec<Frame>,
    pub decode: Vec<Frame>,
}

#[derive(Default)]
pub struct FrameOrder {
    epoch: u32,
    last: u64,
    /// Nothing can be decoded before the first keyframe of a stream.
    started: bool,
    held: BTreeMap<(u32, u64), Frame>,
    waiting_since: Option<Instant>,
}

impl FrameOrder {
    /// The host announced a new stream. Frames of it may have overtaken the announcement.
    pub fn start_epoch(&mut self, epoch: u32, now: Instant) -> Ready {
        self.epoch = epoch;
        self.last = 0;
        self.started = false;
        self.waiting_since = None;
        // Frames from older streams were for a decoder that no longer exists, and the host has
        // forgotten them too.
        self.held = self.held.split_off(&(epoch, 0));
        self.advance(now)
    }

    pub fn push(&mut self, frame: Frame, now: Instant) -> Ready {
        let key = (frame.header.session_epoch, frame.header.frame_id);
        let duplicate = key.0 < self.epoch
            || (key.0 == self.epoch && key.1 <= self.last)
            || self.held.contains_key(&key);
        if duplicate {
            return Ready::default();
        }
        self.held.insert(key, frame);
        self.advance(now)
    }

    fn advance(&mut self, now: Instant) -> Ready {
        let mut ready = Ready::default();
        // The newest keyframe makes everything before it pointless.
        let keyframe = self
            .held
            .range((self.epoch, 0)..=(self.epoch, u64::MAX))
            .rev()
            .find(|(_, f)| f.header.kind == FrameKind::Keyframe)
            .map(|(k, _)| *k);
        if let Some(key) = keyframe {
            let rest = self.held.split_off(&key);
            ready
                .discard
                .extend(std::mem::replace(&mut self.held, rest).into_values());
            let frame = self.held.remove(&key).expect("present");
            self.last = key.1;
            self.started = true;
            ready.decode.push(frame);
        }
        while self.started
            && let Some((&key, frame)) = self.held.first_key_value()
            && key.0 == self.epoch
            && frame.header.reference_frame_id == self.last
        {
            self.last = key.1;
            ready.decode.extend(self.held.remove(&key));
        }
        if self.held.len() > MAX_HELD {
            ready
                .discard
                .extend(std::mem::take(&mut self.held).into_values());
            self.started = false;
        }

        let blocked = self.held.keys().any(|k| k.0 == self.epoch) || !self.started;
        if !blocked {
            self.waiting_since = None;
        } else if self.waiting_since.is_none() || !ready.decode.is_empty() {
            self.waiting_since = Some(now);
        }
        ready
    }

    /// True while frames are stuck behind a missing one.
    pub fn is_blocked(&self) -> bool {
        self.waiting_since.is_some()
    }

    /// True (once per patience interval) when a keyframe should be requested.
    pub fn keyframe_overdue(&mut self, now: Instant) -> bool {
        let overdue = self
            .waiting_since
            .is_some_and(|since| now.saturating_duration_since(since) >= GAP_PATIENCE);
        if overdue {
            self.waiting_since = Some(now);
        }
        overdue
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(epoch: u32, id: u64, key: bool) -> Frame {
        Frame {
            header: VideoFrameHeader {
                session_epoch: epoch,
                frame_id: id,
                reference_frame_id: if key { 0 } else { id - 1 },
                kind: if key {
                    FrameKind::Keyframe
                } else {
                    FrameKind::Delta
                },
                last_input_seq: 0,
                capture_us: 0,
                encode_done_us: 0,
                payload_len: 0,
                damage: vec![],
            },
            payload: Bytes::new(),
            arrival: Arrival::default(),
        }
    }

    fn ids(frames: &[Frame]) -> Vec<u64> {
        frames.iter().map(|f| f.header.frame_id).collect()
    }

    #[test]
    fn reorders_and_drops_duplicates() {
        let now = Instant::now();
        let mut o = FrameOrder::default();
        o.start_epoch(1, now);
        assert_eq!(ids(&o.push(f(1, 1, true), now).decode), [1]);
        assert!(o.push(f(1, 3, false), now).decode.is_empty());
        assert!(o.is_blocked());
        assert!(o.push(f(1, 3, false), now).decode.is_empty());
        assert_eq!(ids(&o.push(f(1, 2, false), now).decode), [2, 3]);
        assert!(!o.is_blocked());
        assert_eq!(o.push(f(1, 2, false), now), Ready::default());
    }

    #[test]
    fn frames_may_overtake_the_announcement() {
        let now = Instant::now();
        let mut o = FrameOrder::default();
        o.start_epoch(1, now);
        o.push(f(1, 1, true), now);
        assert!(o.push(f(2, 1, true), now).decode.is_empty());
        assert!(o.push(f(2, 2, false), now).decode.is_empty());
        assert_eq!(ids(&o.start_epoch(2, now).decode), [1, 2]);
        assert_eq!(o.push(f(1, 2, false), now), Ready::default(), "old stream");
    }

    #[test]
    fn long_gap_asks_for_keyframe_and_recovers() {
        let t0 = Instant::now();
        let mut o = FrameOrder::default();
        o.start_epoch(1, t0);
        o.push(f(1, 1, true), t0);
        o.push(f(1, 3, false), t0);
        assert!(!o.keyframe_overdue(t0 + Duration::from_millis(300)));
        assert!(o.keyframe_overdue(t0 + Duration::from_millis(800)));
        assert!(
            !o.keyframe_overdue(t0 + Duration::from_millis(900)),
            "rate limited"
        );
        let ready = o.push(f(1, 4, true), t0);
        assert_eq!(ids(&ready.discard), [3], "still acknowledged");
        assert_eq!(ids(&ready.decode), [4]);
        assert_eq!(ids(&o.push(f(1, 5, false), t0).decode), [5]);
        assert!(
            !o.keyframe_overdue(t0 + Duration::from_secs(60)),
            "a still screen is fine"
        );
    }

    #[test]
    fn never_decodes_without_keyframe() {
        let now = Instant::now();
        let mut o = FrameOrder::default();
        o.start_epoch(1, now);
        let mut discarded = 0;
        for id in 2..200 {
            let r = o.push(f(1, id, false), now);
            assert!(r.decode.is_empty());
            discarded += r.discard.len();
        }
        assert!(discarded > 100, "memory stays bounded");
        assert!(o.keyframe_overdue(now + Duration::from_secs(1)));
    }
}
