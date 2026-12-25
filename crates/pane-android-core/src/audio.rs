//! Plays desktop sound through AAudio. The output device is open only while there is sound.

#[cfg(target_os = "android")]
use std::ffi::c_void;
#[cfg(target_os = "android")]
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
#[cfg(target_os = "android")]
use std::sync::{Mutex, MutexGuard, mpsc::channel};
use std::time::{Duration, Instant};

use anyhow::Result;
#[cfg(target_os = "android")]
use anyhow::bail;
#[cfg(target_os = "android")]
use bytes::Bytes;
#[cfg(target_os = "android")]
use pane_audio::{CHANNELS, Player, SAMPLE_RATE};
#[cfg(target_os = "android")]
use pane_client::AudioSink;
use tracing::{info, warn};

/// Releases the output device after this long without sound, which saves power.
#[cfg(target_os = "android")]
const CLOSE_AFTER: Duration = Duration::from_secs(3);

#[cfg(target_os = "android")]
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

enum Msg {
    Sound,
    /// The device went away: headphones were plugged in, Bluetooth connected.
    Disconnected,
    #[cfg(test)]
    Stop,
}

#[derive(Default)]
struct WakeState {
    open: AtomicBool,
    saw_sound: AtomicBool,
}

#[derive(Clone)]
struct WakeController {
    wake: Sender<Msg>,
    state: Arc<WakeState>,
}

impl WakeController {
    fn notify_sound(&self) {
        self.state.saw_sound.store(true, Ordering::SeqCst);
        if !self.state.open.load(Ordering::SeqCst) {
            let _ = self.wake.send(Msg::Sound);
        }
    }

    /// Opening and closing takes too long for the network threads and is forbidden in callbacks.
    fn keep_open_with<S, F, W>(
        &self,
        messages: &Receiver<Msg>,
        close_after: Duration,
        retry_delay: Duration,
        mut open_stream: F,
        mut on_wake: W,
    ) where
        F: FnMut() -> Result<S>,
        W: FnMut(),
    {
        let mut stream: Option<S> = None;
        let mut retry_at = Instant::now();
        loop {
            if stream.is_none() {
                match messages.recv() {
                    Ok(Msg::Sound) => {
                        on_wake();
                        self.state.saw_sound.store(false, Ordering::Relaxed);
                        if Instant::now() >= retry_at {
                            match open_stream() {
                                Ok(s) => {
                                    stream = Some(s);
                                    self.state.open.store(true, Ordering::SeqCst);
                                }
                                Err(err) => {
                                    warn!("No sound output: {err:#}");
                                    retry_at = Instant::now() + retry_delay;
                                }
                            }
                        }
                    }
                    Ok(Msg::Disconnected) => on_wake(),
                    #[cfg(test)]
                    Ok(Msg::Stop) => return,
                    Err(_) => return,
                }
            } else {
                match messages.recv_timeout(close_after) {
                    Ok(Msg::Sound) => on_wake(),
                    Ok(Msg::Disconnected) => {
                        on_wake();
                        info!("Sound output changed");
                        self.state.open.store(false, Ordering::SeqCst);
                        stream = None;
                        if self.state.saw_sound.swap(false, Ordering::SeqCst) {
                            let _ = self.wake.send(Msg::Sound);
                        }
                    }
                    #[cfg(test)]
                    Ok(Msg::Stop) => return,
                    Err(RecvTimeoutError::Timeout) => {
                        on_wake();
                        if !self.state.saw_sound.swap(false, Ordering::SeqCst) {
                            self.state.open.store(false, Ordering::SeqCst);
                            stream = None;
                            if self.state.saw_sound.swap(false, Ordering::SeqCst) {
                                let _ = self.wake.send(Msg::Sound);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        }
    }
}

#[cfg(target_os = "android")]
#[derive(Clone)]
pub struct Speaker {
    player: Arc<Mutex<Player>>,
    controller: WakeController,
}

#[cfg(target_os = "android")]
impl Speaker {
    pub fn spawn() -> Result<Self> {
        let player = Arc::new(Mutex::new(Player::new()?));
        let (wake, messages) = channel();
        let controller = WakeController {
            wake,
            state: Arc::new(WakeState::default()),
        };
        let speaker = Self { player, controller };
        let keeper = speaker.clone();
        std::thread::Builder::new()
            .name("pane-sound".into())
            .spawn(move || {
                keeper.controller.keep_open_with(
                    &messages,
                    CLOSE_AFTER,
                    Duration::from_secs(1),
                    || Stream::open(&keeper),
                    || {},
                );
            })?;
        Ok(speaker)
    }
}

#[cfg(target_os = "android")]
impl AudioSink for Speaker {
    fn start(&self) {
        lock(&self.player).restart();
    }

    fn packet(&self, seq: u32, packet: Bytes) {
        lock(&self.player).push(seq, packet, Instant::now());
        self.controller.notify_sound();
    }
}

#[cfg(target_os = "android")]
mod aaudio {
    use super::*;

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
        fn AAudioStreamBuilder_setErrorCallback(
            b: *mut Builder,
            f: ErrorCallback,
            user: *mut c_void,
        );
        fn AAudioStreamBuilder_openStream(b: *mut Builder, stream: *mut *mut AAudioStream) -> i32;
        fn AAudioStreamBuilder_delete(b: *mut Builder) -> i32;
        fn AAudioStream_requestStart(s: *mut AAudioStream) -> i32;
        fn AAudioStream_close(s: *mut AAudioStream) -> i32;
        fn AAudioStream_getFramesPerBurst(s: *mut AAudioStream) -> i32;
        fn AAudioStream_setBufferSizeInFrames(s: *mut AAudioStream, frames: i32) -> i32;
    }

    pub(super) struct Stream {
        raw: *mut AAudioStream,
        /// What the callbacks point to.
        user: *mut Speaker,
    }

    impl Stream {
        pub(super) fn open(speaker: &Speaker) -> Result<Self> {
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
                std::slice::from_raw_parts_mut(
                    out.cast::<f32>(),
                    frames.max(0) as usize * CHANNELS,
                ),
            )
        };
        lock(&speaker.player).fill(out, Instant::now());
        CALLBACK_CONTINUE
    }

    extern "C" fn on_error(_: *mut AAudioStream, user: *mut c_void, _: i32) {
        let _ = unsafe { &*user.cast::<Speaker>() }
            .controller
            .wake
            .send(Msg::Disconnected);
    }
}

#[cfg(target_os = "android")]
use aaudio::Stream;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::channel;

    struct DummyStream(Arc<AtomicUsize>);
    impl Drop for DummyStream {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn idle_has_zero_wakeups_and_audio_avoids_per_packet_wakeups() {
        let (wake, messages) = channel();
        let controller = WakeController {
            wake: wake.clone(),
            state: Arc::new(WakeState::default()),
        };
        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));

        let keeper = controller.clone();
        let (opens_c, closes_c, wakes_c) = (opens.clone(), closes.clone(), wakes.clone());
        let handle = std::thread::spawn(move || {
            keeper.keep_open_with(
                &messages,
                Duration::from_millis(25),
                Duration::from_millis(25),
                || {
                    opens_c.fetch_add(1, Ordering::SeqCst);
                    Ok(DummyStream(closes_c.clone()))
                },
                || {
                    wakes_c.fetch_add(1, Ordering::SeqCst);
                },
            );
        });

        // Idle: wait > 4x close_after; must not wake at all.
        std::thread::sleep(Duration::from_millis(110));
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // First packet opens stream.
        controller.notify_sound();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !controller.state.open.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // 100 packets while open must NOT wake the keeper per packet.
        for _ in 0..100 {
            controller.notify_sound();
        }
        std::thread::sleep(Duration::from_millis(10));
        assert!(
            wakes.load(Ordering::SeqCst) <= 3,
            "woke {} times for 100 packets",
            wakes.load(Ordering::SeqCst)
        );
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        // Silence closes the stream once and stops waking.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        let wakes_after_close = wakes.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_after_close);

        // New sound reopens cleanly.
        controller.notify_sound();
        let deadline = Instant::now() + Duration::from_secs(1);
        while opens.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        let _ = wake.send(Msg::Stop);
        handle.join().unwrap();
    }

    #[test]
    fn disconnect_closes_stream_and_next_packet_reopens() {
        let (wake, messages) = channel();
        let controller = WakeController {
            wake: wake.clone(),
            state: Arc::new(WakeState::default()),
        };
        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));

        let keeper = controller.clone();
        let (opens_c, closes_c) = (opens.clone(), closes.clone());
        let handle = std::thread::spawn(move || {
            keeper.keep_open_with(
                &messages,
                Duration::from_secs(10),
                Duration::from_millis(10),
                || {
                    opens_c.fetch_add(1, Ordering::SeqCst);
                    Ok(DummyStream(closes_c.clone()))
                },
                || {},
            );
        });

        controller.notify_sound();
        let deadline = Instant::now() + Duration::from_secs(1);
        while opens.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = wake.send(Msg::Disconnected);
        while closes.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!controller.state.open.load(Ordering::SeqCst));

        controller.notify_sound();
        while opens.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        let _ = wake.send(Msg::Stop);
        handle.join().unwrap();
    }
}
