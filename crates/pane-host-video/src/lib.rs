//! The PC's screen as a stream of encoded frames.
//!
//! Everything that decides what is sent, when and how finely is shared. What a system has to
//! provide is in one module per system, chosen at build time: `Screen` (capture and the desktop
//! behind it), `open_encoder`, `encodes`, `gpu_buffer_read`, `GpuImage`, `KeptDesktop`, `monitors`, `now_us`,
//! `missing`, `offers`, `restore_settings`.

pub mod cursor;
#[cfg(any(windows, test))]
mod describe;
pub mod encoder;
pub mod frame;
pub mod pipeline;
pub mod quality;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
use linux as system;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod system;

pub use encoder::{EncodeRequest, EncodedPacket, EncoderConfig, VideoEncoder};
pub use pipeline::{
    LinkState, StreamGeometry, VideoControlHandle, VideoEvent, VideoPipeline, VideoPipelineConfig,
};
pub use quality::LinkQuality;
pub use system::{KeptDesktop, missing, monitors, offers, open_encoder, restore_settings};

/// The part of extra screens on Windows that needs an administrator.
#[cfg(windows)]
pub mod extra_screen {
    pub use crate::system::{install, remove, serve};
}
