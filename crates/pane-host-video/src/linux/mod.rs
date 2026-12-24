//! KDE Plasma on Wayland: KWin screencasts over PipeWire, VA-API or NVENC, and nested KWin desktops.

pub mod capture;
pub mod efficiency;
pub mod gpu;
pub mod isolated;
mod needs;
pub mod nvenc;
pub mod vaapi;

use std::path::PathBuf;

use anyhow::{Context, Result};
use pane_proto::{DisplayPreference, Offers, OutputInfo, VideoCodec};
use tracing::warn;

use crate::frame::{CapturedFrame, ScreenInfo};
use capture::{ScreencastCapture, ScreencastSource, probe_wayland_screencast};
use efficiency::EfficiencyProfileGuard;
use isolated::{IsolatedKwinConfig, IsolatedKwinSession};

pub use capture::GpuImage;
pub use efficiency::restore_efficiency_profile_if_active as restore_settings;
pub use gpu::{gpu_buffer_read, open_encoder};
/// A separate desktop that outlives the stream showing it.
pub use isolated::IsolatedKwinSession as KeptDesktop;
pub use needs::missing;

pub fn offers() -> Offers {
    Offers {
        extra_screen: true,
        separate_desktop: true,
    }
}

const VIRTUAL_OUTPUT: &str = "Pane-Virtual";

/// Monitors that can be mirrored. Empty if that cannot be found out.
pub fn monitors() -> Vec<OutputInfo> {
    let probe = probe_wayland_screencast();
    let outputs = probe.map(|p| p.outputs).unwrap_or_default();
    outputs
        .into_iter()
        .filter(|o| !o.name.ends_with(VIRTUAL_OUTPUT))
        .map(|o| OutputInfo {
            name: o.name,
            width: o.width,
            height: o.height,
        })
        .collect()
}

/// Microseconds on the clock captured frames are stamped with (`pw_capture.c` uses the same).
pub fn now_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is valid, and this clock exists on every Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

/// `pane-im` next to this binary, if it is there.
fn input_method_binary() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.with_file_name("pane-im");
    path.is_file().then_some(path)
}

/// Every graphics card that can encode does both.
pub fn encodes(_: VideoCodec) -> bool {
    true
}

/// The screen a client looks at, along with everything set up for it to be there.
pub struct Screen {
    source: Option<ScreencastSource>,
    capture: Option<ScreencastCapture>,
    settings: Option<EfficiencyProfileGuard>,
    desktop: Option<IsolatedKwinSession>,
    resumed: bool,
}

impl Screen {
    /// Gets the desktop ready. `kept` is reused if it is still alive and a separate desktop is
    /// asked for.
    pub fn prepare(
        display: DisplayPreference,
        mirror_output: Option<String>,
        calm: bool,
        kept: Option<KeptDesktop>,
    ) -> Result<Self> {
        let mut desktop = None;
        let mut resumed = false;
        let source = match display {
            DisplayPreference::VirtualMatched {
                width,
                height,
                refresh_mhz,
                scale_percent,
            } => ScreencastSource::VirtualOutput {
                name: VIRTUAL_OUTPUT.to_string(),
                description: "Pane Phone 1:1 Virtual Display".to_string(),
                size: IsolatedKwinConfig {
                    width,
                    height,
                    refresh_mhz,
                    scale_percent,
                    ..Default::default()
                },
            },
            DisplayPreference::MirrorPhysical => ScreencastSource::MirrorOutput {
                output_name: mirror_output,
            },
            DisplayPreference::IsolatedVirtual {
                width,
                height,
                refresh_mhz,
                scale_percent,
            } => {
                let wanted = IsolatedKwinConfig {
                    width,
                    height,
                    refresh_mhz,
                    scale_percent,
                    launch_desktop_shell: true,
                    input_method: input_method_binary(),
                };
                let alive = kept.and_then(|mut kept| kept.is_alive().then_some(kept));
                desktop = Some(match alive {
                    Some(mut kept) => {
                        if let Err(err) = kept.resize(&wanted) {
                            warn!(
                                "Could not resize the running desktop, keeping its size: {err:#}"
                            );
                        }
                        resumed = true;
                        kept
                    }
                    None => IsolatedKwinSession::start(wanted)
                        .context("start isolated kwin_wayland --virtual desktop")?,
                });
                ScreencastSource::MirrorOutput {
                    output_name: Some("Virtual-0".to_string()),
                }
            }
        };
        // Never touch the main desktop's settings for an isolated one.
        let settings = if calm && desktop.is_none() {
            EfficiencyProfileGuard::activate()
                .inspect_err(|err| {
                    warn!("Could not activate KDE efficiency profile (continuing): {err:#}");
                })
                .ok()
        } else {
            None
        };
        Ok(Self {
            source: Some(source),
            capture: None,
            settings,
            desktop,
            resumed,
        })
    }

    /// Starts capturing. `on_ended` runs once if the desktop ends the capture, not for
    /// `stop_capture`.
    pub fn start(
        &mut self,
        on_frame: impl FnMut(&CapturedFrame<'_>) + Send + 'static,
        on_ended: impl FnOnce() + Send + 'static,
    ) -> Result<ScreenInfo> {
        let source = self.source.take().context("capture was started before")?;
        let socket = self.desktop.as_ref().map(|d| d.name());
        let capture = ScreencastCapture::start_on_socket(socket, source, on_frame, on_ended)
            .context("start KDE Wayland + PipeWire capture")?;
        let info = capture.info().clone();
        self.capture = Some(capture);
        Ok(info)
    }

    /// No frame callback runs any more once this returns.
    pub fn stop_capture(&mut self) {
        if let Some(mut capture) = self.capture.take() {
            capture.stop();
        }
    }

    pub fn restore_settings(&mut self) {
        if let Some(mut guard) = self.settings.take()
            && let Err(err) = guard.restore()
        {
            warn!("Could not restore KDE settings: {err:#}");
        }
    }

    /// Settings that cost bandwidth, such as animations, are off for now.
    pub fn settings_changed(&self) -> bool {
        self.settings.is_some()
    }

    /// Name of the separate desktop, if this is one. Input and clipboard need it to reach that
    /// desktop and not the main one.
    pub fn separate_desktop(&self) -> Option<&str> {
        self.desktop.as_ref().map(|d| d.name())
    }

    /// The separate desktop was already running.
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    pub fn take_desktop(&mut self) -> Option<KeptDesktop> {
        self.desktop.take()
    }
}
