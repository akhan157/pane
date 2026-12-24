//! Systems Pane cannot stream yet. Has the shape every system layer needs.

use std::convert::Infallible;
use std::marker::PhantomData;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Result, bail};
use pane_proto::{DisplayPreference, OutputInfo};

use crate::encoder::{EncoderConfig, VideoEncoder};
use crate::frame::{CapturedFrame, ScreenInfo};

#[derive(Debug, Clone, Copy)]
pub struct GpuImage<'a> {
    pub never: Infallible,
    pub borrowed: PhantomData<&'a ()>,
}

pub struct KeptDesktop(Infallible);

impl KeptDesktop {
    pub fn is_alive(&mut self) -> bool {
        match self.0 {}
    }

    pub fn name(&self) -> &str {
        match self.0 {}
    }
}

pub fn monitors() -> Vec<OutputInfo> {
    Vec::new()
}

pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub fn restore_settings() {}

pub fn missing() -> Option<String> {
    Some("Pane cannot show the screen of this system yet.".into())
}

pub fn gpu_buffer_read(_ok: bool) {}

pub fn open_encoder(_: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    bail!("this system is not supported yet")
}

pub struct Screen(Infallible);

impl Screen {
    pub fn prepare(
        _: DisplayPreference,
        _mirror_output: Option<String>,
        _calm: bool,
        _kept: Option<KeptDesktop>,
    ) -> Result<Self> {
        bail!("this system is not supported yet")
    }

    pub fn start(
        &mut self,
        _on_frame: impl FnMut(&CapturedFrame<'_>) + Send + 'static,
        _on_ended: impl FnOnce() + Send + 'static,
    ) -> Result<ScreenInfo> {
        match self.0 {}
    }

    pub fn stop_capture(&mut self) {
        match self.0 {}
    }

    pub fn restore_settings(&mut self) {
        match self.0 {}
    }

    pub fn settings_changed(&self) -> bool {
        match self.0 {}
    }

    pub fn separate_desktop(&self) -> Option<&str> {
        match self.0 {}
    }

    pub fn resumed(&self) -> bool {
        match self.0 {}
    }

    pub fn take_desktop(&mut self) -> Option<KeptDesktop> {
        match self.0 {}
    }
}
