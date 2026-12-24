//! Decides how coarsely each frame is encoded.
//!
//! While something moves, frames are encoded just coarsely enough to be delivered within
//! a fraction of a display interval. As soon as motion pauses, the picture is refined in steps until it is sharp.
//! On a fast link the first step already is; on a slow one text sharpens progressively instead of
//! staying blurry or blocking input feedback behind one huge frame.

use pane_proto::DamageRect;

const REFERENCE_QP: f64 = 26.0;
/// Finest QP worth spending bits on while content is moving.
const MOTION_QP_MIN: u8 = 24;
/// Very coarse, but skipping frames instead makes matters worse: content then moves too far between
/// two frames for the encoder to follow, and every frame that is sent grows several times larger.
const MOTION_QP_MAX: u8 = 50;
/// Below this share of the screen a change is typing, a caret or a button, not motion.
const SMALL_CHANGE: f64 = 0.04;

/// Network conditions as seen by the encoder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkQuality {
    pub bytes_per_sec: f64,
    /// Size a moving frame should not exceed.
    pub frame_bytes: usize,
    /// QP at which a still picture counts as sharp.
    pub sharp_qp: u8,
}

impl Default for LinkQuality {
    fn default() -> Self {
        Self {
            bytes_per_sec: 2_000_000.0,
            frame_bytes: 33_000,
            sharp_qp: 18,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Motion,
    Keyframe,
    Refine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QpChoice {
    pub qp: u8,
    pub background_qp: u8,
}

#[derive(Debug)]
pub struct QualityPolicy {
    /// Bytes per changed pixel at `REFERENCE_QP`, learned separately because refining an existing
    /// picture is much cheaper than drawing a new one.
    motion_cost: f64,
    key_cost: f64,
    refine_cost: f64,
    /// Coarsest QP currently visible anywhere on screen.
    visible_qp: u8,
}

impl Default for QualityPolicy {
    fn default() -> Self {
        Self {
            motion_cost: 0.06,
            key_cost: 0.20,
            refine_cost: 0.05,
            visible_qp: 0,
        }
    }
}

impl QualityPolicy {
    /// QP for the next frame, given the changed area in pixels.
    pub fn choose(
        &self,
        purpose: Purpose,
        changed_px: u64,
        total_px: u64,
        link: &LinkQuality,
    ) -> QpChoice {
        let total = total_px.max(1) as f64;
        let changed = (changed_px as f64).clamp(1.0, total);
        match purpose {
            Purpose::Motion => {
                let budget = link.frame_bytes as f64;
                let floor = if is_small_change(changed_px, total_px) {
                    link.sharp_qp
                } else {
                    MOTION_QP_MIN.max(link.sharp_qp)
                };
                let qp = qp_for(self.motion_cost, changed, budget).clamp(floor, MOTION_QP_MAX);
                QpChoice {
                    qp,
                    // Not free: given a coarse enough QP, the encoder replaces parts that did not
                    // change by something merely similar. What is visible already is a safe limit.
                    background_qp: self.visible_qp.max(qp),
                }
            }
            Purpose::Keyframe => {
                // A keyframe starts or recovers the stream: get *something* readable there fast.
                let budget = (link.bytes_per_sec * 0.06).max(link.frame_bytes as f64);
                let qp = qp_for(self.key_cost, total, budget).clamp(24, 46);
                QpChoice {
                    qp,
                    background_qp: qp,
                }
            }
            Purpose::Refine => {
                // Short steps, so that motion starting in the meantime is not held up for long.
                let budget = link.bytes_per_sec * 0.05;
                let affordable = qp_for(self.refine_cost, total, budget);
                // Always make visible progress, never overshoot the target.
                let at_most = self.visible_qp.saturating_sub(4).max(link.sharp_qp);
                let qp = affordable.clamp(link.sharp_qp, at_most);
                QpChoice {
                    qp,
                    background_qp: qp,
                }
            }
        }
    }

    /// Learns from the size the encoder actually produced.
    pub fn record(
        &mut self,
        purpose: Purpose,
        choice: QpChoice,
        changed_px: u64,
        total_px: u64,
        bytes: usize,
    ) {
        let area = match purpose {
            Purpose::Motion => changed_px.min(total_px),
            Purpose::Keyframe | Purpose::Refine => total_px,
        }
        .max(1) as f64;
        let cost = bytes as f64 / area * 2f64.powf((choice.qp as f64 - REFERENCE_QP) / 6.0);
        match purpose {
            // Tiny updates are dominated by headers and say nothing about scrolling.
            Purpose::Motion if !is_small_change(changed_px, total_px) => {
                learn(&mut self.motion_cost, cost);
            }
            Purpose::Motion => {}
            Purpose::Keyframe => learn(&mut self.key_cost, cost),
            Purpose::Refine => learn(&mut self.refine_cost, cost),
        }
        self.visible_qp = match purpose {
            Purpose::Motion => self.visible_qp.max(choice.qp),
            Purpose::Keyframe | Purpose::Refine => choice.qp,
        };
    }

    pub fn needs_refinement(&self, link: &LinkQuality) -> bool {
        self.visible_qp > link.sharp_qp + 1
    }
}

/// HEVC bitrate roughly halves for every 6 QP steps.
fn qp_for(cost: f64, pixels: f64, budget_bytes: f64) -> u8 {
    let qp = REFERENCE_QP + 6.0 * (cost * pixels / budget_bytes.max(1.0)).log2();
    qp.ceil().clamp(1.0, 51.0) as u8
}

/// Reacts at once when content gets harder, relaxes gradually when it gets easier.
fn learn(estimate: &mut f64, sample: f64) {
    let sample = sample.clamp(0.0005, 2.0);
    let weight = if sample > *estimate { 0.6 } else { 0.25 };
    *estimate += weight * (sample - *estimate);
}

pub fn is_small_change(changed_px: u64, total_px: u64) -> bool {
    changed_px as f64 <= total_px as f64 * SMALL_CHANGE
}

/// Area covered by the damage, counting overlaps once per rectangle, capped at the screen size.
pub fn damaged_pixels(damage: &[DamageRect], total_px: u64) -> u64 {
    if damage.is_empty() {
        return total_px;
    }
    damage
        .iter()
        .map(|r| r.width as u64 * r.height as u64)
        .sum::<u64>()
        .min(total_px)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PX: u64 = 1920 * 1080;

    fn link(mbit: f64) -> LinkQuality {
        let bytes_per_sec = mbit * 125_000.0;
        LinkQuality {
            bytes_per_sec,
            frame_bytes: (bytes_per_sec / 60.0) as usize,
            sharp_qp: 18,
        }
    }

    /// Encoder stand-in: bytes for a given true content cost.
    fn encode(cost: f64, px: u64, qp: u8) -> usize {
        (cost * px as f64 * 2f64.powf((REFERENCE_QP - qp as f64) / 6.0)) as usize
    }

    #[test]
    fn typing_is_sharp_and_scrolling_fits_the_link() {
        let mut p = QualityPolicy::default();
        let l = link(20.0);
        assert_eq!(p.choose(Purpose::Motion, 4_000, PX, &l).qp, 18);

        let mut last = 0;
        for _ in 0..10 {
            let c = p.choose(Purpose::Motion, PX, PX, &l);
            last = encode(0.05, PX, c.qp);
            p.record(Purpose::Motion, c, PX, PX, last);
        }
        assert!(last < l.frame_bytes * 5 / 4, "{last} vs {}", l.frame_bytes);
        assert!(
            last > l.frame_bytes / 3,
            "should use the link it has: {last}"
        );
    }

    #[test]
    fn refinement_always_terminates_sharp() {
        for mbit in [0.5, 3.0, 20.0, 300.0] {
            let l = link(mbit);
            let mut p = QualityPolicy::default();
            let c = p.choose(Purpose::Keyframe, PX, PX, &l);
            p.record(Purpose::Keyframe, c, PX, PX, encode(0.1, PX, c.qp));
            let mut steps = 0;
            while p.needs_refinement(&l) {
                let c = p.choose(Purpose::Refine, PX, PX, &l);
                p.record(Purpose::Refine, c, PX, PX, encode(0.05, PX, c.qp));
                steps += 1;
                assert!(steps < 8, "{mbit} Mbit/s never got sharp");
            }
        }
    }

    #[test]
    fn unchanged_parts_never_get_worse_unnoticed() {
        let mut p = QualityPolicy::default();
        let l = link(3.0);
        let c = p.choose(Purpose::Refine, PX, PX, &l);
        p.record(Purpose::Refine, c, PX, PX, 40_000);
        let t = p.choose(Purpose::Motion, 1_000, PX, &l);
        assert_eq!(t.background_qp, t.qp);
        let m = p.choose(Purpose::Motion, PX / 2, PX, &l);
        p.record(Purpose::Motion, m, PX / 2, PX, 400_000);
        assert!(m.background_qp <= m.qp && p.needs_refinement(&l));
    }

    #[test]
    fn typing_does_not_mark_a_blurry_screen_as_sharp() {
        let mut p = QualityPolicy::default();
        let l = link(3.0);
        let c = p.choose(Purpose::Motion, PX, PX, &l);
        p.record(Purpose::Motion, c, PX, PX, 40_000);
        let t = p.choose(Purpose::Motion, 1_000, PX, &l);
        p.record(Purpose::Motion, t, 1_000, PX, 300);
        assert!(p.needs_refinement(&l));
    }
}
