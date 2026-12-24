//! Desktop sound: Opus in short packets, and a player that hides network jitter behind as little
//! buffering as the link allows.

mod codec;
mod player;

pub use codec::{Decoder, Encoder};
pub use player::Player;

pub const SAMPLE_RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
/// 10 ms. Shorter packets would save a few milliseconds but cost much more in headers.
pub const PACKET_FRAMES: usize = SAMPLE_RATE / 100;
/// Interleaved samples in one packet.
pub const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
