//! The PC's pointer, keyboard, text fields and clipboard.
//!
//! What a system has to provide is in one module per system, chosen at build time:
//! `InputBackend`, `TextFields` and `ClipboardBridge`.

mod clip;
mod pointer;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
use linux as system;
#[cfg(not(target_os = "linux"))]
#[path = "other.rs"]
mod system;

pub use clip::{Copied, CopiedImage, IMAGE_MIMES, ImageSource, next_image_id};
pub use pointer::{ABS_MAX, InputTarget, PointerOutputMapping};
pub use system::{ClipboardBridge, ClipboardError, InputBackend, InputError, TextFields};
