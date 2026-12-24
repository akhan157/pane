//! Windows: Desktop Duplication, and the encoders Media Foundation offers.

mod capture;
mod convert;
mod encoder;
mod extra;

use std::convert::Infallible;
use std::sync::Once;

use anyhow::{Result, bail};
use pane_proto::{DisplayPreference, Offers, OutputInfo};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use crate::frame::{CapturedFrame, ScreenInfo};
pub use encoder::{encodes, open_encoder};
pub use extra::{install, remove, serve};

pub fn offers() -> Offers {
    Offers {
        extra_screen: extra::installed(),
        separate_desktop: false,
    }
}

/// The screen as Windows hands it out, for as long as the capture callback runs.
#[derive(Debug, Clone, Copy)]
pub struct GpuImage<'a> {
    /// How to turn the picture to see it as on the monitor.
    pub turn: convert::Turn,
    pub texture: &'a ID3D11Texture2D,
}

/// Windows has no clean way to run a second desktop that nobody sees.
pub struct KeptDesktop(Infallible);

impl KeptDesktop {
    pub fn is_alive(&mut self) -> bool {
        match self.0 {}
    }

    pub fn name(&self) -> &str {
        match self.0 {}
    }
}

impl Drop for KeptDesktop {
    fn drop(&mut self) {}
}

/// Without this, Windows tells programs smaller sizes than screens have.
fn real_pixels() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: only changes what this process is told. Fails if that was chosen already.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    });
}

pub fn monitors() -> Vec<OutputInfo> {
    real_pixels();
    let outputs = capture::outputs().unwrap_or_default();
    outputs
        .into_iter()
        .filter(|o| !extra::is_extra(o))
        .map(|o| OutputInfo {
            name: o.name,
            width: o.rect.width,
            height: o.rect.height,
        })
        .collect()
}

/// Ticks of the clock frames are stamped with, in microseconds.
fn ticks_us(ticks: i64) -> u64 {
    static PER_SECOND: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let per_second = *PER_SECOND.get_or_init(|| {
        let mut frequency = 0;
        // SAFETY: cannot fail since Windows XP.
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency.max(1)
    });
    (i128::from(ticks) * 1_000_000 / i128::from(per_second)) as u64
}

pub fn now_us() -> u64 {
    let mut ticks = 0;
    // SAFETY: cannot fail since Windows XP.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    ticks_us(ticks)
}

pub fn restore_settings() {}

pub fn missing() -> Option<String> {
    real_pixels();
    match capture::outputs() {
        Ok(outputs) if outputs.is_empty() && !extra::installed() => {
            Some("No monitor is connected to this PC.".into())
        }
        Ok(_) => None,
        Err(err) => Some(format!(
            "Pane cannot see the graphics card of this PC: {err}."
        )),
    }
}

pub fn gpu_buffer_read(_ok: bool) {}

pub struct Screen {
    output: capture::Output,
    capture: Option<capture::Capture>,
    // Goes last.
    _extra: Option<extra::ExtraScreen>,
}

impl Screen {
    pub fn prepare(
        display: DisplayPreference,
        mirror_output: Option<String>,
        _calm: bool,
        _kept: Option<KeptDesktop>,
    ) -> Result<Self> {
        real_pixels();
        let extra = match display {
            DisplayPreference::MirrorPhysical => {
                extra::tidy();
                None
            }
            DisplayPreference::VirtualMatched {
                width,
                height,
                refresh_mhz,
                scale_percent,
            } => Some(extra::ExtraScreen::open(
                (width, height),
                refresh_mhz,
                scale_percent,
            )?),
            DisplayPreference::IsolatedVirtual { .. } => {
                bail!("Windows has no separate desktops. Choose the PC's screen.")
            }
        };
        let output = match &extra {
            Some(extra) => extra.output.clone(),
            None => capture::pick(mirror_output.as_deref())?,
        };
        Ok(Self {
            output,
            capture: None,
            _extra: extra,
        })
    }

    pub fn start(
        &mut self,
        on_frame: impl FnMut(&CapturedFrame<'_>) + Send + 'static,
        on_ended: impl FnOnce() + Send + 'static,
    ) -> Result<ScreenInfo> {
        let (capture, info) = capture::Capture::start(&self.output, on_frame, on_ended)?;
        self.capture = Some(capture);
        Ok(info)
    }

    pub fn stop_capture(&mut self) {
        self.capture = None;
    }

    pub fn restore_settings(&mut self) {}

    pub fn settings_changed(&self) -> bool {
        false
    }

    pub fn separate_desktop(&self) -> Option<&str> {
        None
    }

    pub fn resumed(&self) -> bool {
        false
    }

    pub fn take_desktop(&mut self) -> Option<KeptDesktop> {
        None
    }
}
