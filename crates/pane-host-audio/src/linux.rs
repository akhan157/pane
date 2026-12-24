//! Records an output device through PipeWire.

use std::ffi::{CString, c_char, c_void};
use std::ptr::NonNull;

use anyhow::{Context, Result};

/// Receives interleaved 48 kHz stereo samples.
type OnSamples = Box<dyn FnMut(&[f32]) + Send>;
type Callback = extern "C" fn(*mut c_void, *const f32, u32);

#[repr(C)]
struct PaneAudio {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn pane_audio_start(
        target: *const c_char,
        callback: Callback,
        user: *mut c_void,
    ) -> *mut PaneAudio;
    fn pane_audio_stop(audio: *mut PaneAudio);
}

/// Records until dropped.
pub struct Recording {
    raw: NonNull<PaneAudio>,
    /// Used by the recording thread for as long as `raw` runs.
    on_samples: *mut OnSamples,
}

unsafe impl Send for Recording {}

impl Recording {
    pub fn start(target: Option<&str>, f: impl FnMut(&[f32]) + Send + 'static) -> Result<Self> {
        let target = target.map(CString::new).transpose()?;
        let on_samples: *mut OnSamples = Box::into_raw(Box::new(Box::new(f)));
        let raw = unsafe {
            pane_audio_start(
                target.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
                deliver,
                on_samples.cast(),
            )
        };
        let raw = NonNull::new(raw);
        if raw.is_none() {
            drop(unsafe { Box::from_raw(on_samples) });
        }
        let raw = raw.context("PipeWire did not accept the recording")?;
        Ok(Self { raw, on_samples })
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        unsafe {
            pane_audio_stop(self.raw.as_ptr());
            // The thread that used it is gone.
            drop(Box::from_raw(self.on_samples));
        }
    }
}

extern "C" fn deliver(user: *mut c_void, samples: *const f32, count: u32) {
    if samples.is_null() || count == 0 {
        return;
    }
    let (on_samples, samples) = unsafe {
        (
            &mut *user.cast::<OnSamples>(),
            std::slice::from_raw_parts(samples, count as usize),
        )
    };
    on_samples(samples);
}
