//! Systems Pane cannot control yet. Has the shape every system layer needs.

use std::convert::Infallible;
use std::path::PathBuf;

use pane_proto::ControlMessage;
use tokio::sync::mpsc;

use crate::clip::{Copied, ImageSource};
use crate::pointer::InputTarget;

#[derive(Debug, thiserror::Error)]
#[error("this system is not supported yet")]
pub struct InputError;
pub type ClipboardError = InputError;

pub struct InputBackend(Infallible);

impl InputBackend {
    pub fn open(_: &InputTarget) -> Result<Self, InputError> {
        Err(InputError)
    }

    pub fn handle_pointer_move(&mut self, _: u64, _: u16, _: u16) -> Result<(), InputError> {
        match self.0 {}
    }

    pub fn handle_control_message(&mut self, _: &ControlMessage) -> Result<bool, InputError> {
        match self.0 {}
    }

    pub fn type_text(&mut self, _: &str) -> Result<(), InputError> {
        match self.0 {}
    }

    pub fn delete_surrounding(&mut self, _before: u32, _after: u32) -> Result<(), InputError> {
        match self.0 {}
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        match self.0 {}
    }
}

pub struct TextFields;

impl TextFields {
    pub fn open_main(
        _socket: Option<PathBuf>,
        _on_focus: impl Fn(ControlMessage) + Clone + Send + 'static,
    ) -> Self {
        Self
    }

    pub fn open_separate(_name: &str, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self
    }

    pub fn listen(_socket: PathBuf, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self
    }

    pub async fn deliver(&self, _: &ControlMessage) -> bool {
        false
    }
}

pub struct ClipboardBridge(Infallible);

impl ClipboardBridge {
    pub fn start() -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        Err(InputError)
    }

    pub fn start_separate(_name: &str) -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        Err(InputError)
    }

    pub async fn set_text(&self, _: String) -> Result<(), ClipboardError> {
        match self.0 {}
    }

    pub fn set_image(&self, _: String, _: ImageSource) -> Result<(), ClipboardError> {
        match self.0 {}
    }
}
