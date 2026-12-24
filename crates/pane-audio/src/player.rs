use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;

use crate::{Decoder, PACKET_SAMPLES};

const PACKET: Duration = Duration::from_millis(10);
/// Playing starts this much later than the most punctual packets would allow, plus the jitter.
const MARGIN: Duration = Duration::from_millis(10);
const MAX_DELAY: Duration = Duration::from_millis(250);
/// A pause this long means that the desktop was silent, not that the network was slow.
const NEW_SOUND: Duration = Duration::from_millis(400);
/// How often to check whether more is buffered than necessary.
const TRIM_EVERY: u32 = 100;
const MAX_CONCEALED: u32 = 5;

/// Turns packets that arrive irregularly into a steady stream of samples.
///
/// The host sends nothing during silence, so running dry is normal.
pub struct Player {
    decoder: Decoder,
    waiting: BTreeMap<u32, Bytes>,
    /// Next packet to play; `None` before the first one.
    next: Option<u32>,
    playing: bool,
    /// When the oldest waiting packet arrived, while not playing.
    waiting_since: Option<Instant>,
    jitter: Jitter,
    /// Fewest packets that were waiting during the current check, and how long it has run.
    fewest: usize,
    played: u32,
    concealed: u32,
    pcm: Box<[f32; PACKET_SAMPLES]>,
    /// Samples of `pcm` already handed out.
    used: usize,
}

impl Player {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new()?,
            waiting: BTreeMap::new(),
            next: None,
            playing: false,
            waiting_since: None,
            jitter: Jitter::default(),
            fewest: usize::MAX,
            played: 0,
            concealed: 0,
            pcm: Box::new([0.0; PACKET_SAMPLES]),
            used: PACKET_SAMPLES,
        })
    }

    /// Forgets everything of the previous connection. The host counts from zero again.
    pub fn restart(&mut self) {
        self.waiting.clear();
        self.next = None;
        self.playing = false;
        self.waiting_since = None;
        self.jitter = Jitter::default();
    }

    pub fn push(&mut self, seq: u32, packet: Bytes, now: Instant) {
        self.jitter.on_packet(seq, now);
        if self.next.is_some_and(|next| seq < next) {
            return;
        }
        self.waiting.insert(seq, packet);
        if !self.playing {
            self.waiting_since.get_or_insert(now);
        }
        // Nothing is taking samples, for example because the output device is being replaced.
        while self.waiting.len() > (MAX_DELAY.as_millis() / PACKET.as_millis()) as usize {
            if let Some((seq, _)) = self.waiting.pop_first() {
                self.next = Some(seq + 1);
            }
        }
    }

    /// Fills `out` with interleaved samples. Silence if there is nothing to play.
    pub fn fill(&mut self, mut out: &mut [f32], now: Instant) {
        while !out.is_empty() {
            if self.used == PACKET_SAMPLES {
                if !self.decode_next(now) {
                    out.fill(0.0);
                    return;
                }
                self.used = 0;
            }
            let n = out.len().min(PACKET_SAMPLES - self.used);
            let (head, rest) = out.split_at_mut(n);
            head.copy_from_slice(&self.pcm[self.used..self.used + n]);
            self.used += n;
            out = rest;
        }
    }

    /// Whether `pcm` holds something new to play.
    fn decode_next(&mut self, now: Instant) -> bool {
        if !self.playing {
            let Some(since) = self.waiting_since else {
                return false;
            };
            if now.saturating_duration_since(since) < self.jitter.delay() {
                return false;
            }
            self.playing = true;
            self.waiting_since = None;
            self.next = self.waiting.keys().next().copied();
            self.fewest = usize::MAX;
            self.played = 0;
            self.concealed = 0;
        }
        self.trim();

        let Some(next) = self.next else { return false };
        let packet = self.waiting.remove(&next);
        if packet.is_some() {
            self.concealed = 0;
        } else {
            self.concealed += 1;
            // Fades out instead of cutting off, then waits for enough packets again.
            if self.concealed
                > if self.waiting.is_empty() {
                    1
                } else {
                    MAX_CONCEALED
                }
            {
                self.playing = false;
                self.waiting_since = (!self.waiting.is_empty()).then_some(now);
                return false;
            }
        }
        // Keep the place while dry: the packet may only be late.
        if packet.is_some() || !self.waiting.is_empty() {
            self.next = Some(next + 1);
        }
        let decoded = self.decoder.decode(packet.as_deref(), &mut self.pcm);
        if decoded.is_err() {
            self.pcm.fill(0.0);
        }
        true
    }

    /// Skips a packet when more than necessary has been waiting for a whole second, which also
    /// makes up for the clocks of the two devices running at different speeds.
    fn trim(&mut self) {
        self.fewest = self.fewest.min(self.waiting.len());
        self.played += 1;
        if self.played < TRIM_EVERY {
            return;
        }
        let needed = self.jitter.delay().as_millis().div_ceil(PACKET.as_millis()) as usize;
        if self.fewest > needed
            && let Some((seq, _)) = self.waiting.pop_first()
        {
            self.next = Some(seq + 1);
        }
        self.fewest = usize::MAX;
        self.played = 0;
    }
}

/// How irregularly packets arrive.
#[derive(Default)]
struct Jitter {
    /// Arrival and number of the packet that others are compared with.
    base: Option<(Instant, u32)>,
    last: Option<Instant>,
    /// Lateness that recent packets stayed below. Rises at once, falls slowly.
    late: Duration,
}

impl Jitter {
    fn on_packet(&mut self, seq: u32, now: Instant) {
        let paused = self
            .last
            .is_none_or(|l| now.saturating_duration_since(l) > NEW_SOUND);
        self.last = Some(now);
        let Some((base, first)) = self.base.filter(|_| !paused) else {
            self.base = Some((now, seq));
            return;
        };
        let expected = if seq >= first {
            base + PACKET * (seq - first)
        } else {
            base.checked_sub(PACKET * (first - seq)).unwrap_or(base)
        };
        if now < expected {
            // The most punctual one so far.
            self.base = Some((now, seq));
        } else {
            // Slowly gives up an old reference, in case the clocks drift apart.
            self.base = Some((base + Duration::from_micros(2), first));
        }
        let late = now.saturating_duration_since(expected);
        self.late = late.max(self.late.mul_f32(0.999));
    }

    fn delay(&self) -> Duration {
        (self.late + MARGIN).min(MAX_DELAY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CHANNELS, Encoder, PACKET_FRAMES, SAMPLE_RATE};

    fn tone(count: usize) -> Vec<Bytes> {
        let mut encoder = Encoder::new().unwrap();
        (0..count)
            .map(|p| {
                let mut pcm = [0.0; PACKET_SAMPLES];
                for i in 0..PACKET_FRAMES {
                    let t = (p * PACKET_FRAMES + i) as f32 / SAMPLE_RATE as f32;
                    let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                    pcm[i * CHANNELS..][..CHANNELS].fill(v);
                }
                encoder.encode(&pcm).unwrap()
            })
            .collect()
    }

    struct Heard {
        /// Loudness of every 2 ms after the first sound.
        level: Vec<f32>,
        /// From the first packet's arrival to its sound.
        delay: Duration,
        leftover: usize,
    }

    /// Plays packets that arrive at the given times (ms), asking for 2 ms at a time as phones do.
    fn listen(packets: &[(u32, u64, Bytes)], until_ms: u64) -> Heard {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut player = Player::new().unwrap();
        let mut level = Vec::new();
        let mut delay = None;
        for ms in (0..until_ms).step_by(2) {
            for (seq, _, data) in packets.iter().filter(|p| p.1 / 2 * 2 == ms) {
                if *seq == 0 {
                    player.restart();
                }
                player.push(*seq, data.clone(), at(ms));
            }
            let mut out = [0.0; 96 * CHANNELS];
            player.fill(&mut out, at(ms));
            let rms = (out.iter().map(|v| v * v).sum::<f32>() / out.len() as f32).sqrt();
            if rms > 0.05 && delay.is_none() {
                delay = Some(Duration::from_millis(ms - packets[0].1));
            }
            if delay.is_some() {
                level.push(rms);
            }
        }
        Heard {
            level,
            delay: delay.expect("something was heard"),
            leftover: player.waiting.len(),
        }
    }

    fn quiet(level: &[f32]) -> usize {
        level.iter().filter(|l| **l < 0.05).count()
    }

    #[test]
    fn a_steady_link_adds_little_delay_and_no_gaps() {
        let packets: Vec<_> = tone(300)
            .into_iter()
            .enumerate()
            .map(|(i, p)| (i as u32, i as u64 * 10, p))
            .collect();
        let heard = listen(&packets, 2900);
        assert!(
            heard.delay <= Duration::from_millis(16),
            "{:?}",
            heard.delay
        );
        assert_eq!(quiet(&heard.level), 0);
    }

    #[test]
    fn a_lost_packet_is_covered_up() {
        let packets: Vec<_> = tone(200)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 37 != 36)
            .map(|(i, p)| (i as u32, i as u64 * 10 + 3, p))
            .collect();
        // Jitter makes the player keep the following packet at hand.
        let jittery: Vec<_> = packets
            .into_iter()
            .map(|(s, t, p)| (s, t + u64::from(s % 3) * 8, p))
            .collect();
        let heard = listen(&jittery, 1900);
        assert!(
            quiet(&heard.level[100..]) == 0,
            "{} quiet",
            quiet(&heard.level[100..])
        );
    }

    #[test]
    fn learns_how_much_jitter_to_expect_and_forgets_it_again() {
        // Every 20th packet is 60 ms late for 2 s, then the link is steady for 20 s.
        let packets: Vec<_> = tone(2200)
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                let late = if i < 200 && i % 20 == 19 { 60 } else { 0 };
                (i as u32, i as u64 * 10 + late, p)
            })
            .collect();
        let heard = listen(&packets, 21_990);
        assert_eq!(quiet(&heard.level[500..]), 0, "gaps after the first second");
        assert!(
            heard.leftover <= 3,
            "{} packets still buffered",
            heard.leftover
        );
    }

    #[test]
    fn starts_again_after_silence_and_after_a_reconnect() {
        let t = tone(300);
        let part = |range: std::ops::Range<usize>, seq: usize, at: u64| {
            let t = &t;
            range.clone().map(move |i| {
                (
                    (i - range.start + seq) as u32,
                    at + (i - range.start) as u64 * 10,
                    t[i].clone(),
                )
            })
        };
        let packets: Vec<_> = part(0..50, 0, 0)
            .chain(part(50..100, 50, 2000))
            // A new connection counts from zero.
            .chain(part(100..150, 0, 4000))
            .collect();
        let heard = listen(&packets, 5000);
        let second = |ms: usize| &heard.level[ms / 2..(ms + 400) / 2];
        assert!(quiet(second(1000)) == 200);
        assert_eq!(quiet(second(2040)), 0);
        assert!(quiet(second(3000)) == 200);
        assert_eq!(quiet(second(4040)), 0);
    }
}
