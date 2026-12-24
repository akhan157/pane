//! Decodes a stream, reads the time stamps and prints one line of results.

use crate::scene::{CODE_H, Kind, Scene, luma, now_us, read};

unsafe extern "C" {
    fn dec_open(hevc: i32) -> *mut libc::c_void;
    fn dec_push(d: *mut libc::c_void, data: *mut u8, len: i32, y: *mut *mut u8, stride: *mut i32, w: *mut i32, h: *mut i32) -> i32;
}

struct Seen {
    n: u32,
    drawn_us: u64,
    arrived_us: u64,
}

pub struct Analyzer {
    dec: *mut libc::c_void,
    kind: Kind,
    scene: Option<Scene>,
    reference: Vec<u32>,
    seen: Vec<Seen>,
    unreadable: usize,
    errors: usize,
    bytes: u64,
    warmup_until: u64,
    started: u64,
    /// Quality of pictures that arrived while the content was changing.
    moving: Vec<f64>,
    /// Quality of the latest picture of the current content, and those of earlier content just
    /// before it changed.
    last: Option<(u32, f64)>,
    settled: Vec<f64>,
    sharp_after: Vec<u64>,
    sharp_pending: Option<(u32, u64)>,
}

unsafe impl Send for Analyzer {}

impl Analyzer {
    pub fn new(hevc: bool, kind: Kind) -> Self {
        let now = now_us();
        Self {
            dec: unsafe { dec_open(hevc as i32) },
            kind,
            scene: None,
            reference: vec![],
            seen: vec![],
            unreadable: 0,
            errors: 0,
            bytes: 0,
            warmup_until: now + 3_000_000,
            started: now,
            moving: vec![],
            last: None,
            settled: vec![],
            sharp_after: vec![],
            sharp_pending: None,
        }
    }

    pub fn push(&mut self, data: &mut [u8], arrived_us: u64) {
        let (mut y, mut stride, mut w, mut h) = (std::ptr::null_mut(), 0, 0, 0);
        let r = unsafe { dec_push(self.dec, data.as_mut_ptr(), data.len() as i32, &mut y, &mut stride, &mut w, &mut h) };
        let warm = arrived_us >= self.warmup_until;
        if warm {
            self.bytes += data.len() as u64;
            self.errors += (r < 0) as usize;
        }
        if r != 1 {
            return;
        }
        let (stride, w, h) = (stride as usize, w as usize, h as usize);
        let plane = unsafe { std::slice::from_raw_parts(y, stride * h) };
        let Some((n, t)) = read(plane, stride) else {
            self.unreadable += warm as usize;
            return;
        };
        if !warm {
            return;
        }
        let new = self.seen.last().is_none_or(|s| s.n != n);
        if new && let Some((_, q)) = self.last {
            self.settled.push(q);
        }
        if new {
            // The stamp has 40 bits.
            let drawn_us = (now_us() & !0xff_ffff_ffff) | t;
            self.seen.push(Seen { n, drawn_us, arrived_us });
            self.sharp_pending = Some((n, drawn_us));
        }
        // Quality costs far more than decoding. Sample it, so as not to hold up acknowledgements.
        let sample = self.kind != Kind::Scroll || self.seen.len().is_multiple_of(10) || !new;
        if !sample {
            self.last = None;
            return;
        }
        let q = self.psnr(plane, stride, w, h, n, t);
        if new && self.kind != Kind::Type {
            self.moving.push(q);
        }
        if q >= 40.0 && let Some((m, at)) = self.sharp_pending && m == n {
            self.sharp_after.push(arrived_us - at);
            self.sharp_pending = None;
        }
        self.last = Some((n, q));
    }

    fn psnr(&mut self, y: &[u8], stride: usize, w: usize, h: usize, n: u32, t: u64) -> f64 {
        let kind = self.kind;
        let scene = self.scene.get_or_insert_with(|| Scene::new(w, h, kind));
        if (scene.w, scene.h) != (w, h) {
            return 0.0;
        }
        self.reference.resize(w * h, 0);
        scene.draw(n, t, &mut self.reference);
        let (mut sum, mut count) = (0f64, 0u64);
        for row in (CODE_H + 8..h).step_by(3) {
            for x in (0..w).step_by(2) {
                let d = (y[row * stride + x] as f32 - luma(self.reference[row * w + x])) as f64;
                sum += d * d;
                count += 1;
            }
        }
        10.0 * (255.0 * 255.0 / (sum / count as f64).max(1e-6)).log10()
    }

    pub fn report(&self, label: &str) {
        let secs = (now_us() - self.started.max(self.warmup_until)) as f64 / 1e6;
        let mut lat: Vec<f64> = self
            .seen
            .iter()
            .map(|s| (s.arrived_us as f64 - s.drawn_us as f64) / 1000.0)
            .collect();
        lat.sort_by(f64::total_cmp);
        let p = |q: f64| lat.get(((lat.len().max(1) - 1) as f64 * q) as usize).copied().unwrap_or(f64::NAN);
        let skipped: i64 = self
            .seen
            .windows(2)
            .map(|w| ((w[1].n as i64 - w[0].n as i64) & 0xffff) - 1)
            .filter(|d| (0..1000).contains(d))
            .sum();
        let drawn = self.seen.len() as i64 + skipped;
        let avg = |v: &[f64]| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
        let mut sharp: Vec<f64> = self.sharp_after.iter().map(|u| *u as f64 / 1000.0).collect();
        sharp.sort_by(f64::total_cmp);
        println!(
            "RESULT {label} n={} p50={:.1} p95={:.1} p99={:.1} max={:.1} shown={:.0}% mbps={:.2} psnr_move={:.1} psnr_still={:.1} sharp_ms={:.0} err={} unread={}",
            self.seen.len(), p(0.5), p(0.95), p(0.99), p(1.0),
            100.0 * self.seen.len() as f64 / drawn.max(1) as f64,
            self.bytes as f64 * 8.0 / 1e6 / secs,
            avg(&self.moving), avg(&self.settled),
            sharp.get(sharp.len() / 2).copied().unwrap_or(f64::NAN),
            self.errors, self.unreadable,
        );
    }
}
