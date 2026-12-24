//! The PC's sound as a stream of Opus packets. Nothing is produced while the PC is silent.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod system;
#[cfg(not(target_os = "linux"))]
#[path = "other.rs"]
mod system;

use anyhow::{Context, Result};
use bytes::Bytes;
use pane_audio::{Encoder, PACKET_SAMPLES};
use tokio::sync::mpsc;
use tracing::warn;

/// Quieter than the last bit of 16-bit sound.
const SILENCE: f32 = 1.0 / 65_536.0;
/// Packets still sent after the sound ends, so that it can fade out.
const TAIL_PACKETS: u32 = 20;

/// Records until dropped.
pub struct SoundCapture {
    _recording: system::Recording,
}

impl SoundCapture {
    /// Whatever the default output device plays, or the device called `target`.
    pub fn start(target: Option<&str>) -> Result<(Self, mpsc::Receiver<Bytes>)> {
        let (tx, rx) = mpsc::channel(16);
        let mut packetizer = Packetizer::new(tx)?;
        let recording = system::Recording::start(target, move |samples| packetizer.push(samples))?;
        Ok((
            Self {
                _recording: recording,
            },
            rx,
        ))
    }
}

struct Packetizer {
    encoder: Encoder,
    pcm: Box<[f32; PACKET_SAMPLES]>,
    filled: usize,
    silent_packets: u32,
    out: mpsc::Sender<Bytes>,
}

impl Packetizer {
    fn new(out: mpsc::Sender<Bytes>) -> Result<Self> {
        Ok(Self {
            encoder: Encoder::new().context("sound encoder")?,
            pcm: Box::new([0.0; PACKET_SAMPLES]),
            filled: 0,
            silent_packets: TAIL_PACKETS,
            out,
        })
    }

    fn push(&mut self, mut samples: &[f32]) {
        while !samples.is_empty() {
            let n = samples.len().min(PACKET_SAMPLES - self.filled);
            self.pcm[self.filled..self.filled + n].copy_from_slice(&samples[..n]);
            self.filled += n;
            samples = &samples[n..];
            if self.filled == PACKET_SAMPLES {
                self.filled = 0;
                self.finish_packet();
            }
        }
    }

    fn finish_packet(&mut self) {
        if self.pcm.iter().any(|s| s.abs() > SILENCE) {
            self.silent_packets = 0;
        } else if self.silent_packets >= TAIL_PACKETS {
            return;
        } else {
            self.silent_packets += 1;
        }
        match self.encoder.encode(&self.pcm) {
            // A full queue means that the session is stuck; old sound is worthless by then.
            Ok(packet) => drop(self.out.try_send(packet)),
            Err(err) => warn!("Sound packet lost: {err:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_costs_nothing() {
        let (tx, mut rx) = mpsc::channel(1000);
        let mut p = Packetizer::new(tx).unwrap();
        p.push(&vec![0.0; PACKET_SAMPLES * 50]);
        assert!(rx.try_recv().is_err());
        // Pieces of any size, as PipeWire delivers them.
        for _ in 0..PACKET_SAMPLES * 10 / 96 {
            p.push(&[0.25; 96]);
        }
        p.push(&vec![0.0; PACKET_SAMPLES * 50]);
        let mut packets = 0;
        while rx.try_recv().is_ok() {
            packets += 1;
        }
        assert_eq!(packets, 10 + TAIL_PACKETS);
    }

    /// Plays a quiet tone into a silent test device of its own and records that.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_records_an_output_device() {
        use std::process::{Command, Stdio};
        let run = |args: &[&str]| Command::new("pactl").args(args).output();
        let Ok(loaded) = run(&[
            "load-module",
            "module-null-sink",
            "sink_name=pane_test_sink",
        ]) else {
            eprintln!("skipped: no pactl");
            return;
        };
        if !loaded.status.success() {
            eprintln!("skipped: no sound server");
            return;
        }
        let module = String::from_utf8_lossy(&loaded.stdout).trim().to_string();
        let tone: Vec<u8> = (0..48_000 * 2)
            .flat_map(|i| (((i / 2) as f32 * 0.06).sin() * 0.25).to_le_bytes())
            .collect();
        let started = SoundCapture::start(Some("pane_test_sink"));
        let mut player = Command::new("pacat")
            .args([
                "--device=pane_test_sink",
                "--format=float32le",
                "--rate=48000",
                "--channels=2",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(player.stdin.as_mut().unwrap(), &tone).unwrap();
        drop(player.stdin.take());
        let _ = player.wait();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let packets = started.map(|(capture, mut rx)| {
            drop(capture);
            std::iter::from_fn(move || rx.try_recv().ok()).count()
        });
        let _ = run(&["unload-module", &module]);
        // The queue holds 16; more than that was recorded in a second.
        assert_eq!(packets.unwrap(), 16);
    }
}
