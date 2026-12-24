//! Thin wrapper around `AMediaCodec` in asynchronous mode.

use std::ffi::{CStr, c_char, c_long, c_void};
use std::ptr;
use std::sync::mpsc;

use anyhow::{Result, bail};
use pane_client::StreamConfig;
use pane_proto::VideoCodec;

use crate::decoder::{Backend, CodecEvent, Msg};

#[repr(C)]
pub struct ANativeWindow {
    _private: [u8; 0],
}
#[repr(C)]
struct AMediaCodec {
    _private: [u8; 0],
}
#[repr(C)]
struct AMediaFormat {
    _private: [u8; 0],
}
#[repr(C)]
struct BufferInfo {
    offset: i32,
    size: i32,
    presentation_time_us: i64,
    flags: u32,
}
#[repr(C)]
struct AsyncCallbacks {
    input: extern "C" fn(*mut AMediaCodec, *mut c_void, i32),
    output: extern "C" fn(*mut AMediaCodec, *mut c_void, i32, *mut BufferInfo),
    format: extern "C" fn(*mut AMediaCodec, *mut c_void, *mut AMediaFormat),
    error: extern "C" fn(*mut AMediaCodec, *mut c_void, i32, i32, *const c_char),
}

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_fromSurface(
        env: *mut jni::sys::JNIEnv,
        surface: jni::sys::jobject,
    ) -> *mut ANativeWindow;
    fn ANativeWindow_release(window: *mut ANativeWindow);
}

#[link(name = "mediandk")]
unsafe extern "C" {
    fn AMediaFormat_new() -> *mut AMediaFormat;
    fn AMediaFormat_delete(format: *mut AMediaFormat) -> i32;
    fn AMediaFormat_setString(f: *mut AMediaFormat, name: *const c_char, value: *const c_char);
    fn AMediaFormat_setInt32(f: *mut AMediaFormat, name: *const c_char, value: i32);
    fn AMediaCodec_createDecoderByType(mime: *const c_char) -> *mut AMediaCodec;
    fn AMediaCodec_delete(codec: *mut AMediaCodec) -> i32;
    fn AMediaCodec_configure(
        codec: *mut AMediaCodec,
        format: *const AMediaFormat,
        surface: *mut ANativeWindow,
        crypto: *mut c_void,
        flags: u32,
    ) -> i32;
    fn AMediaCodec_setAsyncNotifyCallback(
        codec: *mut AMediaCodec,
        callbacks: AsyncCallbacks,
        userdata: *mut c_void,
    ) -> i32;
    fn AMediaCodec_start(codec: *mut AMediaCodec) -> i32;
    fn AMediaCodec_stop(codec: *mut AMediaCodec) -> i32;
    fn AMediaCodec_setOutputSurface(codec: *mut AMediaCodec, surface: *mut ANativeWindow) -> i32;
    fn AMediaCodec_getInputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        size: *mut usize,
    ) -> *mut u8;
    fn AMediaCodec_queueInputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        offset: c_long,
        size: usize,
        time: u64,
        flags: u32,
    ) -> i32;
    fn AMediaCodec_releaseOutputBuffer(codec: *mut AMediaCodec, index: usize, render: bool) -> i32;
    fn AMediaCodec_releaseOutputBufferAtTime(
        codec: *mut AMediaCodec,
        index: usize,
        time_ns: i64,
    ) -> i32;
}

/// An owned reference to the native window behind a Java `Surface`.
pub struct Window(*mut ANativeWindow);
unsafe impl Send for Window {}

impl Window {
    /// # Safety
    /// `env` and `surface` must be valid for the duration of the call.
    pub unsafe fn from_surface(
        env: *mut jni::sys::JNIEnv,
        surface: jni::sys::jobject,
    ) -> Option<Self> {
        let window = unsafe { ANativeWindow_fromSurface(env, surface) };
        (!window.is_null()).then_some(Self(window))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe { ANativeWindow_release(self.0) };
    }
}

struct Callback {
    generation: u32,
    tx: mpsc::Sender<Msg<Window>>,
}

fn notify(userdata: *mut c_void, event: CodecEvent) {
    let callback = unsafe { &*userdata.cast::<Callback>() };
    let _ = callback.tx.send(Msg::Codec(callback.generation, event));
}

extern "C" fn on_input(_: *mut AMediaCodec, user: *mut c_void, index: i32) {
    notify(user, CodecEvent::Input(index as usize));
}
extern "C" fn on_output(_: *mut AMediaCodec, user: *mut c_void, index: i32, info: *mut BufferInfo) {
    let time = unsafe { (*info).presentation_time_us };
    notify(user, CodecEvent::Output(index as usize, time as u64));
}
extern "C" fn on_format(_: *mut AMediaCodec, _: *mut c_void, _: *mut AMediaFormat) {}
extern "C" fn on_error(
    _: *mut AMediaCodec,
    user: *mut c_void,
    error: i32,
    _: i32,
    _: *const c_char,
) {
    notify(user, CodecEvent::Error(error));
}

/// A running decoder.
pub struct MediaCodec {
    raw: *mut AMediaCodec,
    callback: *mut Callback,
}
unsafe impl Send for MediaCodec {}

fn check(status: i32, what: &str) -> Result<()> {
    if status != 0 {
        bail!("{what} failed: {status}");
    }
    Ok(())
}

impl MediaCodec {
    fn try_open(
        config: &StreamConfig,
        window: &Window,
        low_latency: bool,
        callback: Callback,
    ) -> Result<Self> {
        let mime: &CStr = match config.codec {
            VideoCodec::Hevc => c"video/hevc",
            VideoCodec::H264 => c"video/avc",
        };
        let raw = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr()) };
        if raw.is_null() {
            bail!("no decoder for {mime:?}");
        }
        // From here on, dropping `codec` cleans up.
        let codec = Self {
            raw,
            callback: Box::into_raw(Box::new(callback)),
        };
        unsafe {
            check(
                AMediaCodec_setAsyncNotifyCallback(
                    raw,
                    AsyncCallbacks {
                        input: on_input,
                        output: on_output,
                        format: on_format,
                        error: on_error,
                    },
                    codec.callback.cast(),
                ),
                "set callbacks",
            )?;
            let format = AMediaFormat_new();
            let set = |name: &CStr, value: i32| AMediaFormat_setInt32(format, name.as_ptr(), value);
            AMediaFormat_setString(format, c"mime".as_ptr(), mime.as_ptr());
            set(c"width", config.width as i32);
            set(c"height", config.height as i32);
            // Large enough for any keyframe of a sharp desktop.
            set(c"max-input-size", 8 * 1024 * 1024);
            set(c"priority", 0);
            if low_latency {
                set(c"low-latency", 1);
                // Snapdragon: output pictures as soon as they are decoded.
                set(c"vendor.qti-ext-dec-low-latency.enable", 1);
                set(c"vendor.qti-ext-dec-picture-order.enable", 1);
            }
            let status = AMediaCodec_configure(raw, format, window.0, ptr::null_mut(), 0);
            AMediaFormat_delete(format);
            check(status, "configure")?;
            check(AMediaCodec_start(raw), "start")?;
        }
        Ok(codec)
    }
}

impl Backend for MediaCodec {
    type Window = Window;

    fn open(
        config: &StreamConfig,
        window: &Window,
        generation: u32,
        tx: mpsc::Sender<Msg<Window>>,
    ) -> Result<Self> {
        let callback = |tx| Callback { generation, tx };
        Self::try_open(config, window, true, callback(tx.clone())).or_else(|err| {
            tracing::warn!("Low-latency decoder unavailable: {err:#}");
            Self::try_open(config, window, false, callback(tx))
        })
    }

    fn set_window(&mut self, window: &Window) -> Result<()> {
        check(
            unsafe { AMediaCodec_setOutputSurface(self.raw, window.0) },
            "change surface",
        )
    }

    fn queue(&mut self, index: usize, data: &[u8], time_us: u64, keyframe: bool) -> Result<()> {
        unsafe {
            let mut size = 0;
            let buffer = AMediaCodec_getInputBuffer(self.raw, index, &mut size);
            if buffer.is_null() || size < data.len() {
                bail!("frame of {} bytes does not fit into {size}", data.len());
            }
            ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len());
            let flags = u32::from(keyframe);
            check(
                AMediaCodec_queueInputBuffer(self.raw, index, 0, data.len(), time_us, flags),
                "queue frame",
            )
        }
    }

    fn release(&mut self, index: usize, show: bool) -> Result<()> {
        let status = unsafe {
            if show {
                let mut now: libc::timespec = std::mem::zeroed();
                libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
                let now_ns = now.tv_sec * 1_000_000_000 + now.tv_nsec;
                AMediaCodec_releaseOutputBufferAtTime(self.raw, index, now_ns)
            } else {
                AMediaCodec_releaseOutputBuffer(self.raw, index, false)
            }
        };
        check(status, "release picture")
    }
}

impl Drop for MediaCodec {
    fn drop(&mut self) {
        unsafe {
            AMediaCodec_stop(self.raw);
            // Waits for callbacks in progress.
            AMediaCodec_delete(self.raw);
            drop(Box::from_raw(self.callback));
        }
    }
}
