//! Records what Windows plays, through WASAPI.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const RATE: u32 = 48_000;
/// 32-bit numbers with a fraction, as in `mmreg.h`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// How often to look whether another device became the default one, and to wait for one at all.
const LOOK: Duration = Duration::from_secs(1);

/// Records until dropped.
pub struct Recording {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Recording {
    /// Goes along when the user switches to other speakers.
    pub fn start(target: Option<&str>, mut f: impl FnMut(&[f32]) + Send + 'static) -> Result<Self> {
        if target.is_some() {
            bail!("only the default device can be recorded");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("pane-sound".into())
            .spawn(move || {
                // SAFETY: this thread uses it until it ends.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                while !stopped.load(Ordering::SeqCst) {
                    let recorded = Device::open().and_then(|d| d.record(&stopped, &mut f));
                    if let Err(err) = recorded {
                        debug!("No sound: {err:#}");
                        let until = Instant::now() + LOOK;
                        while !stopped.load(Ordering::SeqCst) && Instant::now() < until {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .context("spawn sound")?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: open until here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Device {
    devices: IMMDeviceEnumerator,
    id: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Set when there is something to read.
    ready: Event,
}

fn default_device(devices: &IMMDeviceEnumerator) -> Result<(IMMDevice, String)> {
    // SAFETY: the text is freed after it was copied.
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = device.GetId()?;
        let copy = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        Ok((device, copy?))
    }
}

impl Device {
    fn open() -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // SAFETY: `format` outlives the call, and the event is closed after the client is gone.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let (device, id) = default_device(&devices).context("no speakers")?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None)
                .context("record the speakers")?;
            let ready = Event(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(ready.0)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                devices,
                id,
                client,
                capture,
                ready,
            })
        }
    }

    /// Returns when another device should be recorded.
    fn record(&self, stop: &AtomicBool, f: &mut impl FnMut(&[f32])) -> Result<()> {
        let mut looked = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            // SAFETY: what is read stays valid until it is released.
            unsafe {
                WaitForSingleObject(self.ready.0, 100);
                while self.capture.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut flags) = (0, 0);
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let count = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        f(&vec![0.0; count]);
                    } else if count > 0 {
                        f(std::slice::from_raw_parts(data.cast::<f32>(), count));
                    }
                    self.capture.ReleaseBuffer(frames)?;
                }
            }
            if looked.elapsed() > LOOK {
                looked = Instant::now();
                if default_device(&self.devices)?.1 != self.id {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: running since `open`.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows::core::PCWSTR;

    #[test]
    #[ignore = "plays a tone on the speakers"]
    fn live_records_the_speakers() {
        let tone: Vec<u8> = (0..RATE)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 8000.0) as i16
            })
            .flat_map(|s| [s, s])
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
        wav[4..8].copy_from_slice(&(36 + tone.len() as u32).to_le_bytes());
        wav.extend(RATE.to_le_bytes());
        wav.extend((RATE * 4).to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend((tone.len() as u32).to_le_bytes());
        wav.extend(tone);

        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&heard);
        let recording = Recording::start(None, move |s| into.lock().unwrap().extend_from_slice(s));
        thread::sleep(Duration::from_millis(500));
        // SAFETY: the sound is in memory until it was played.
        let played =
            unsafe { PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, SND_MEMORY | SND_SYNC) };
        assert!(played.as_bool());
        thread::sleep(Duration::from_millis(300));
        drop(recording.unwrap());
        let heard = heard.lock().unwrap();
        let left: Vec<f32> = heard.iter().step_by(2).copied().collect();
        let loud = left.iter().filter(|s| s.abs() > 0.05).count();
        assert!(
            loud > RATE as usize / 2,
            "{loud} loud samples of {}",
            left.len()
        );
        // 440 times a second it goes up through zero.
        let first = left.iter().position(|s| s.abs() > 0.05).unwrap();
        let middle = &left[first + 4_800..first + 28_800];
        let ups = middle
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((215..=225).contains(&ups), "{ups} in half a second");
    }
}
