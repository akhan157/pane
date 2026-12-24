//! KDE Plasma on Wayland: uinput and KWin for input, `pane-im` and AT-SPI for text fields,
//! `ext-data-control` for the clipboard.

pub mod atspi;
pub mod clipboard;
mod fake_input_protocol;
pub mod im_bridge;
mod text_fields;
pub mod uinput;
pub mod wayland_fake_input;

pub use clipboard::{ClipboardBridge, ClipboardError};
pub use text_fields::TextFields;
pub use uinput::InputError;
pub use wayland_fake_input::InputBackend;
