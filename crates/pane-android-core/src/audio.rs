//! Plays desktop sound through AAudio. The output device is open only while there is sound.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use bytes::Bytes;
use pane_audio::{CHANNELS, Player, SAMPLE_RATE};
use pane_client::AudioSink;
use tracing::{info, warn};

/// Releases the output device after this long without sound, which saves power.
const CLOSE_AFTER: Duration = Duration::from_secs(3);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

enum Msg {
    Sound,
    /// The device went away: headphones were plugged in, Bluetooth connected.
    Disconnected,
}

#[derive(Clone)]
pub struct Speaker {
    player: Arc<Mutex<Player>>,
    wake: Sender<Msg>,
}

impl Speaker {
    pub fn spawn() -> Result<Self> {
        let player = Arc::new(Mutex::new(Player::new()?));
        let (wake, messages) = channel();
        let speaker = Self { player, wake };
        let keeper = speaker.clone();
        std::thread::Builder::new()
            .name("pane-sound".into())
            .spawn(move || keeper.keep_open(&messages))?;
        Ok(speaker)
    }

    /// Opening and closing takes too long for the network threads and is forbidden in callbacks.
    fn keep_open(&self, messages: &Receiver<Msg>) {
        let mut stream: Option<Stream> = None;
        let mut retry_at = Instant::now();
        loop {
            match messages.recv_timeout(CLOSE_AFTER) {
                Ok(Msg::Sound) if stream.is_none() && Instant::now() >= retry_at => {
                    match Stream::open(self) {
                        Ok(s) => stream = Some(s),
                        Err(err) => {
                            warn!("No sound output: {err:#}");
                            retry_at = Instant::now() + Duration::from_secs(1);
                        }
                    }
                }
                Ok(Msg::Sound) => {}
                Ok(Msg::Disconnected) => {
                    info!("Sound output changed");
                    stream = None;
                }
                Err(RecvTimeoutError::Timeout) => stream = None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

impl AudioSink for Speaker {
    fn start(&self) {
        lock(&self.player).restart();
    }

    fn packet(&self, seq: u32, packet: Bytes) {
        lock(&self.player).push(seq, packet, Instant::now());
        let _ = self.wake.send(Msg::Sound);
    }
}

type AAudioStream = c_void;
type Builder = c_void;
type DataCallback = extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, i32) -> i32;
type ErrorCallback = extern "C" fn(*mut AAudioStream, *mut c_void, i32);

const FORMAT_PCM_FLOAT: i32 = 2;
const PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
const USAGE_MEDIA: i32 = 1;
const CALLBACK_CONTINUE: i32 = 0;

#[link(name = "aaudio")]
unsafe extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut *mut Builder) -> i32;
    fn AAudioStreamBuilder_setFormat(b: *mut Builder, format: i32);
    fn AAudioStreamBuilder_setSampleRate(b: *mut Builder, rate: i32);
    fn AAudioStreamBuilder_setChannelCount(b: *mut Builder, channels: i32);
    fn AAudioStreamBuilder_setPerformanceMode(b: *mut Builder, mode: i32);
    fn AAudioStreamBuilder_setUsage(b: *mut Builder, usage: i32);
    fn AAudioStreamBuilder_setDataCallback(b: *mut Builder, f: DataCallback, user: *mut c_void);
    fn AAudioStreamBuilder_setErrorCallback(b: *mut Builder, f: ErrorCallback, user: *mut c_void);
    fn AAudioStreamBuilder_openStream(b: *mut Builder, stream: *mut *mut AAudioStream) -> i32;
    fn AAudioStreamBuilder_delete(b: *mut Builder) -> i32;
    fn AAudioStream_requestStart(s: *mut AAudioStream) -> i32;
    fn AAudioStream_close(s: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesPerBurst(s: *mut AAudioStream) -> i32;
    fn AAudioStream_setBufferSizeInFrames(s: *mut AAudioStream, frames: i32) -> i32;
}

struct Stream {
    raw: *mut AAudioStream,
    /// What the callbacks point to.
    user: *mut Speaker,
}

impl Stream {
    fn open(speaker: &Speaker) -> Result<Self> {
        let user = Box::into_raw(Box::new(speaker.clone()));
        let mut stream = Self {
            raw: null_mut(),
            user,
        };
        unsafe {
            let mut b = null_mut();
            let code = AAudio_createStreamBuilder(&mut b);
            if code != 0 {
                bail!("AAudio builder: {code}");
            }
            AAudioStreamBuilder_setFormat(b, FORMAT_PCM_FLOAT);
            AAudioStreamBuilder_setSampleRate(b, SAMPLE_RATE as i32);
            AAudioStreamBuilder_setChannelCount(b, CHANNELS as i32);
            AAudioStreamBuilder_setPerformanceMode(b, PERFORMANCE_MODE_LOW_LATENCY);
            AAudioStreamBuilder_setUsage(b, USAGE_MEDIA);
            AAudioStreamBuilder_setDataCallback(b, on_data, user.cast());
            AAudioStreamBuilder_setErrorCallback(b, on_error, user.cast());
            let code = AAudioStreamBuilder_openStream(b, &mut stream.raw);
            AAudioStreamBuilder_delete(b);
            if code != 0 {
                stream.raw = null_mut();
                bail!("AAudio open: {code}");
            }
            let burst = AAudioStream_getFramesPerBurst(stream.raw);
            AAudioStream_setBufferSizeInFrames(stream.raw, burst * 2);
            let code = AAudioStream_requestStart(stream.raw);
            if code != 0 {
                bail!("AAudio start: {code}");
            }
            info!(burst, "Playing sound");
        }
        Ok(stream)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if !self.raw.is_null() {
                // Waits for running callbacks.
                AAudioStream_close(self.raw);
            }
            drop(Box::from_raw(self.user));
        }
    }
}

extern "C" fn on_data(
    _: *mut AAudioStream,
    user: *mut c_void,
    out: *mut c_void,
    frames: i32,
) -> i32 {
    let (speaker, out) = unsafe {
        (
            &*user.cast::<Speaker>(),
            std::slice::from_raw_parts_mut(out.cast::<f32>(), frames.max(0) as usize * CHANNELS),
        )
    };
    lock(&speaker.player).fill(out, Instant::now());
    CALLBACK_CONTINUE
}

extern "C" fn on_error(_: *mut AAudioStream, user: *mut c_void, _: i32) {
    let _ = unsafe { &*user.cast::<Speaker>() }
        .wake
        .send(Msg::Disconnected);
}
