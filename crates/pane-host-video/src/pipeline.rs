use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use pane_proto::{
    ClientHello, ControlMessage, DamageRect, Datagram, Decoder, DisplayPreference, FrameKind,
    VideoCodec, VideoFrameHeader,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::cursor::{CursorTracker, convert_cursor_to_rgba};
use crate::encoder::{EncodeRequest, EncoderConfig, VideoEncoder};
use crate::frame::{CapturedFrame, CapturedPixels};
use crate::quality::{LinkQuality, Purpose, QualityPolicy, damaged_pixels, is_small_change};
use crate::system::{KeptDesktop, Screen, encodes, gpu_buffer_read, now_us, open_encoder};

/// Quiet time after the last change before the picture is refined.
const REFINE_DELAY: Duration = Duration::from_millis(80);

const REFINE_PATIENCE: Duration = Duration::from_millis(400);

/// Configuration for a live `VideoPipeline` session.
#[derive(Debug, Clone)]
pub struct VideoPipelineConfig {
    pub display: DisplayPreference,
    pub decoder: Decoder,
    pub session_epoch: u32,
    pub mirror_output_name: Option<String>,
    /// Pause animations, blur and the blinking caret of the main desktop meanwhile.
    pub calm_desktop: bool,
}

impl Default for VideoPipelineConfig {
    fn default() -> Self {
        Self {
            display: DisplayPreference::MirrorPhysical,
            decoder: VideoCodec::Hevc.into(),
            session_epoch: 1,
            mirror_output_name: None,
            calm_desktop: true,
        }
    }
}

impl VideoPipelineConfig {
    /// Builds a pipeline configuration from a client's `ClientHello` handshake.
    pub fn from_client_hello(hello: &ClientHello, session_epoch: u32) -> Self {
        // The device's favorite among those this PC can encode.
        let known = hello.decoders.iter().find(|d| encodes(d.codec));
        let mut decoder = *known
            .or(hello.decoders.first())
            .unwrap_or(&VideoCodec::Hevc.into());
        if decoder.codec == VideoCodec::H264 {
            // More than this, the encoders do not do.
            decoder.max_long = decoder.max_long.min(4096);
            decoder.max_short = decoder.max_short.min(2304);
        }
        Self {
            display: hello.display,
            decoder,
            session_epoch,
            mirror_output_name: hello.mirror_output.clone(),
            calm_desktop: true,
        }
    }
}

/// Negotiated stream dimensions, compositor output layout, and backend metadata.
#[derive(Debug, Clone)]
pub struct StreamGeometry {
    pub logical_width: u32,
    pub logical_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    /// Captured output's top-left X in global compositor logical space.
    pub output_x: i32,
    /// Captured output's top-left Y in global compositor logical space.
    pub output_y: i32,
    /// Captured output's logical width.
    pub output_w: u32,
    /// Captured output's logical height.
    pub output_h: u32,
    /// Leftmost X of the combined multi-monitor desktop bounding box.
    pub desktop_min_x: i32,
    /// Topmost Y of the combined multi-monitor desktop bounding box.
    pub desktop_min_y: i32,
    /// Total width of the combined multi-monitor desktop bounding box.
    pub desktop_w: u32,
    /// Total height of the combined multi-monitor desktop bounding box.
    pub desktop_h: u32,
    pub selected_codec: VideoCodec,
    pub efficiency_profile_active: bool,
    pub backend_name: &'static str,
    /// Name of the separate desktop, if the client looks at one. Input, text and clipboard must
    /// go there and nowhere else.
    pub separate_desktop: Option<String>,
    /// The isolated desktop was already running and has been reattached.
    pub desktop_resumed: bool,
}

impl StreamGeometry {
    /// Remaps output-local normalized pointer coordinates (`0..=65535`) onto the combined
    /// multi-monitor desktop normalized space (`0..=65535`) expected by `/dev/uinput` `EV_ABS`.
    pub fn map_normalized_to_desktop(&self, norm_x: u16, norm_y: u16) -> (u16, u16) {
        let dw = self.desktop_w.max(1) as f64;
        let dh = self.desktop_h.max(1) as f64;
        let abs_x = (self.output_x as f64) + (norm_x as f64 / 65535.0) * (self.output_w as f64);
        let abs_y = (self.output_y as f64) + (norm_y as f64 / 65535.0) * (self.output_h as f64);
        let mapped_x = (((abs_x - self.desktop_min_x as f64) / dw) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16;
        let mapped_y = (((abs_y - self.desktop_min_y as f64) / dh) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16;
        (mapped_x, mapped_y)
    }
}

/// Output events emitted by `VideoPipeline` to `paned`.
#[derive(Debug, Clone)]
pub enum VideoEvent {
    EncodedFrame {
        header: VideoFrameHeader,
        bitstream: Bytes,
    },
    CursorShape {
        shape_id: u32,
        width: u16,
        height: u16,
        hotspot_x: i16,
        hotspot_y: i16,
        is_text_ibeam: bool,
        rgba_zstd: Vec<u8>,
    },
    CursorPos {
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        shape_id: u32,
        visible: bool,
    },
    /// The compositor ended the capture (monitor unplugged, desktop closed, KWin restarted).
    CaptureEnded,
}

impl VideoEvent {
    pub fn into_control_message(&self) -> Option<ControlMessage> {
        match self {
            VideoEvent::CursorShape {
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                is_text_ibeam,
                rgba_zstd,
            } => Some(ControlMessage::CursorShape {
                shape_id: *shape_id,
                width: *width,
                height: *height,
                hotspot_x: *hotspot_x,
                hotspot_y: *hotspot_y,
                is_text_ibeam: *is_text_ibeam,
                rgba_zstd: rgba_zstd.clone(),
            }),
            _ => None,
        }
    }

    pub fn into_datagram(&self) -> Option<Datagram> {
        match self {
            VideoEvent::CursorPos {
                seq,
                norm_x,
                norm_y,
                shape_id,
                visible,
            } => Some(Datagram::CursorSync {
                seq: *seq,
                norm_x: *norm_x,
                norm_y: *norm_y,
                shape_id: *shape_id,
                visible: *visible,
            }),
            _ => None,
        }
    }
}

/// What the network can currently take. Updated by the session on every acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkState {
    pub max_frames: usize,
    pub max_bytes: usize,
    pub ack_timeout: Duration,
    pub quality: LinkQuality,
}

impl Default for LinkState {
    fn default() -> Self {
        Self {
            max_frames: 3,
            max_bytes: 200_000,
            ack_timeout: Duration::from_millis(800),
            quality: LinkQuality::default(),
        }
    }
}

/// Frames sent but not acknowledged yet.
#[derive(Default)]
struct InFlight {
    link: LinkState,
    frames: BTreeMap<u64, (usize, Instant)>,
    bytes: usize,
}

impl InFlight {
    /// Whether one more frame may be sent now. Frames whose acknowledgement is long overdue are
    /// written off first, so a lost acknowledgement can delay the stream but never stop it.
    fn has_room(&mut self, now: Instant) -> bool {
        let timeout = self.link.ack_timeout;
        let mut expired = 0;
        while let Some((&id, &(bytes, sent))) = self.frames.first_key_value() {
            if now.saturating_duration_since(sent) < timeout {
                break;
            }
            self.frames.remove(&id);
            self.bytes -= bytes;
            expired += 1;
        }
        if expired > 0 {
            debug!(expired, "wrote off unacknowledged frames");
        }
        self.frames.len() < self.link.max_frames && self.bytes < self.link.max_bytes
    }

    fn insert(&mut self, id: u64, bytes: usize, now: Instant) {
        self.bytes += bytes;
        self.frames.insert(id, (bytes, now));
    }

    fn ack(&mut self, id: u64) {
        if let Some((bytes, _)) = self.frames.remove(&id) {
            self.bytes -= bytes;
        }
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    /// When `has_room` may next change without an acknowledgement arriving.
    fn next_expiry(&self) -> Option<Instant> {
        self.frames
            .first_key_value()
            .map(|(_, (_, sent))| *sent + self.link.ack_timeout)
    }
}

fn bounding_rect(rects: &[DamageRect]) -> Option<DamageRect> {
    let first = rects.first()?;
    let mut min_x = first.x as u32;
    let mut min_y = first.y as u32;
    let mut max_x = first.x as u32 + first.width as u32;
    let mut max_y = first.y as u32 + first.height as u32;
    for r in &rects[1..] {
        min_x = min_x.min(r.x as u32);
        min_y = min_y.min(r.y as u32);
        max_x = max_x.max(r.x as u32 + r.width as u32);
        max_y = max_y.max(r.y as u32 + r.height as u32);
    }
    Some(DamageRect {
        x: min_x.min(u16::MAX as u32) as u16,
        y: min_y.min(u16::MAX as u32) as u16,
        width: (max_x - min_x).min(u16::MAX as u32) as u16,
        height: (max_y - min_y).min(u16::MAX as u32) as u16,
    })
}

/// Encoder state. Holding this lock is what serializes frame ids with the reference chain.
struct EncoderState {
    encoder: Option<Box<dyn VideoEncoder>>,
    config: EncoderConfig,
    policy: QualityPolicy,
    next_frame_id: u64,
    last_frame_id: u64,
    needs_keyframe: bool,
    /// The encoder holds a frame that has not been sent because the network was busy.
    unsent: bool,
    unsent_damage: Vec<DamageRect>,
    unsent_capture_us: u64,
    has_frame: bool,
    /// A new capture has been asked for.
    capture_failed: bool,
}

impl EncoderState {
    fn add_damage(&mut self, damage: &[DamageRect]) {
        self.unsent_damage
            .extend(damage.iter().filter(|r| r.width > 0 && r.height > 0));
        if self.unsent_damage.len() > 12
            && let Some(bound) = bounding_rect(&self.unsent_damage)
        {
            self.unsent_damage = vec![bound];
        }
    }
}

#[derive(Default)]
struct Wake {
    pending: bool,
    refine_at: Option<Instant>,
    /// Refinement came due while frames were in flight; since when it has been waiting.
    refine_waiting: Option<Instant>,
}

/// The pointer as the client should see it.
struct Pointer {
    tracker: CursorTracker,
    /// The newest shape and position not sent yet. They wait here while the stream is paused.
    shape: Option<VideoEvent>,
    pos: Option<VideoEvent>,
}

struct Shared {
    session_epoch: u32,
    paused: AtomicBool,
    stopped: AtomicBool,
    last_input_seq: AtomicU64,
    encoder: Mutex<EncoderState>,
    in_flight: Mutex<InFlight>,
    wake: Mutex<Wake>,
    wake_cv: Condvar,
    pointer: Mutex<Pointer>,
    /// Unbounded on purpose: video volume is bounded by `InFlight`, and silently dropping an
    /// encoded frame would corrupt every frame that references it.
    events: mpsc::UnboundedSender<VideoEvent>,
}

/// A panic while holding one of these locks must not take the whole session down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(
        session_epoch: u32,
        config: EncoderConfig,
        encoder: Option<Box<dyn VideoEncoder>>,
        events: mpsc::UnboundedSender<VideoEvent>,
    ) -> Self {
        Self {
            session_epoch,
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            last_input_seq: AtomicU64::new(0),
            encoder: Mutex::new(EncoderState {
                encoder,
                config,
                policy: QualityPolicy::default(),
                next_frame_id: 1,
                last_frame_id: 0,
                needs_keyframe: true,
                unsent: false,
                unsent_damage: Vec::new(),
                unsent_capture_us: 0,
                has_frame: false,
                capture_failed: false,
            }),
            in_flight: Mutex::new(InFlight::default()),
            wake: Mutex::new(Wake::default()),
            wake_cv: Condvar::new(),
            pointer: Mutex::new(Pointer {
                tracker: CursorTracker::new(),
                shape: None,
                pos: None,
            }),
            events,
        }
    }

    fn kick(&self) {
        lock(&self.wake).pending = true;
        self.wake_cv.notify_one();
    }

    fn schedule_refine(&self, at: Option<Instant>) {
        let mut wake = lock(&self.wake);
        wake.refine_at = at;
        wake.refine_waiting = None;
        drop(wake);
        self.wake_cv.notify_one();
    }

    /// Like `schedule_refine`, but keeps an earlier deadline. Otherwise a spinner or a blinking
    /// caret would keep postponing the refinement of everything else on screen.
    fn ensure_refine(&self, at: Instant) {
        let mut wake = lock(&self.wake);
        if wake.refine_waiting.is_none() {
            wake.refine_at = Some(wake.refine_at.map_or(at, |t| t.min(at)));
        }
        drop(wake);
        self.wake_cv.notify_one();
    }

    /// Sends what is new about the pointer, unless the stream is paused.
    fn send_pointer(&self, pointer: &mut Pointer) {
        if self.paused() {
            return;
        }
        // The shape goes first, as the position refers to it.
        for event in [pointer.shape.take(), pointer.pos.take()]
            .into_iter()
            .flatten()
        {
            let _ = self.events.send(event);
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

/// Cheap `Clone + Send + Sync` control handle for steering a running `VideoPipeline`.
#[derive(Clone)]
pub struct VideoControlHandle {
    shared: Arc<Shared>,
}

impl VideoControlHandle {
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::SeqCst);
        if paused {
            self.shared.schedule_refine(None);
        } else {
            self.shared.send_pointer(&mut lock(&self.shared.pointer));
            self.restart_stream();
        }
        debug!(paused, "VideoPipeline pause state updated");
    }

    /// Sends a keyframe of the current picture right away, even if nothing on screen changes.
    pub fn request_keyframe(&self) {
        lock(&self.shared.encoder).needs_keyframe = true;
        self.shared.kick();
    }

    /// Like `request_keyframe`, but also forgets frames the client will never acknowledge.
    pub fn restart_stream(&self) {
        lock(&self.shared.in_flight).clear();
        self.request_keyframe();
    }

    pub fn set_last_input_seq(&self, seq: u64) {
        self.shared.last_input_seq.fetch_max(seq, Ordering::Relaxed);
    }

    pub fn update_link(&self, link: LinkState) {
        lock(&self.shared.in_flight).link = link;
    }

    pub fn on_frame_ack(&self, frame_id: u64) {
        lock(&self.shared.in_flight).ack(frame_id);
        self.shared.kick();
    }

    pub fn in_flight(&self) -> usize {
        lock(&self.shared.in_flight).frames.len()
    }
}

/// Captures a screen, encodes what changes and hands it to the session.
pub struct VideoPipeline {
    geometry: StreamGeometry,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    screen: Screen,
}

impl VideoPipeline {
    /// Starts capture and encoder, and the separate desktop if one is asked for.
    /// `kept_desktop` is reused when it is still alive and an isolated desktop was requested.
    pub fn start(
        config: VideoPipelineConfig,
        kept_desktop: Option<KeptDesktop>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<VideoEvent>)> {
        let screen = Screen::prepare(
            config.display,
            config.mirror_output_name,
            config.calm_desktop,
            kept_desktop,
        )?;

        let (events, event_rx) = mpsc::unbounded_channel::<VideoEvent>();
        let enc_cfg = EncoderConfig {
            decoder: config.decoder,
            ..EncoderConfig::default()
        };
        let shared = Arc::new(Shared::new(
            config.session_epoch,
            enc_cfg.clone(),
            None,
            events,
        ));

        // Built before anything can fail below, so that `Drop` always cleans up in order.
        let mut pipeline = Self {
            geometry: StreamGeometry {
                logical_width: 0,
                logical_height: 0,
                coded_width: 0,
                coded_height: 0,
                output_x: 0,
                output_y: 0,
                output_w: 0,
                output_h: 0,
                desktop_min_x: 0,
                desktop_min_y: 0,
                desktop_w: 0,
                desktop_h: 0,
                selected_codec: config.decoder.codec,
                efficiency_profile_active: screen.settings_changed(),
                backend_name: "",
                separate_desktop: screen.separate_desktop().map(str::to_string),
                desktop_resumed: screen.resumed(),
            },
            shared: shared.clone(),
            worker: None,
            screen,
        };

        // Hold the encoder lock until it is open, so the first captured frames wait for it.
        let mut enc = lock(&shared.encoder);
        let frame_shared = shared.clone();
        let ended_shared = shared.clone();
        let started = pipeline.screen.start(
            move |frame| handle_captured_frame(&frame_shared, frame),
            move || {
                if !ended_shared.stopped.load(Ordering::SeqCst) {
                    let _ = ended_shared.events.send(VideoEvent::CaptureEnded);
                }
            },
        );
        let neg = match started {
            Ok(info) => info,
            Err(err) => {
                drop(enc);
                return Err(err);
            }
        };

        let (coded_w, coded_h) = config.decoder.fit(neg.physical_width, neg.physical_height);
        enc.config = EncoderConfig {
            width: coded_w,
            height: coded_h,
            nominal_fps: (neg.refresh_mhz / 1000).clamp(30, 144),
            ..enc_cfg
        };
        let opened = open_encoder(enc.config.clone()).context("open hardware video encoder");
        let encoder = match opened {
            Ok(encoder) => encoder,
            Err(err) => {
                shared.stopped.store(true, Ordering::SeqCst);
                drop(enc);
                return Err(err);
            }
        };
        let backend_name = encoder.backend_name();
        enc.encoder = Some(encoder);
        drop(enc);

        let worker_shared = shared.clone();
        pipeline.worker = Some(
            thread::Builder::new()
                .name("pane-encode".into())
                .spawn(move || worker_loop(&worker_shared))
                .context("spawn encode worker")?,
        );

        pipeline.geometry = StreamGeometry {
            logical_width: neg.logical_width,
            logical_height: neg.logical_height,
            coded_width: coded_w,
            coded_height: coded_h,
            output_x: neg.layout.output_x,
            output_y: neg.layout.output_y,
            output_w: neg.layout.output_w,
            output_h: neg.layout.output_h,
            desktop_min_x: neg.layout.desktop_min_x,
            desktop_min_y: neg.layout.desktop_min_y,
            desktop_w: neg.layout.desktop_w,
            desktop_h: neg.layout.desktop_h,
            backend_name,
            ..pipeline.geometry.clone()
        };
        info!(geometry = ?pipeline.geometry, "VideoPipeline started");
        Ok((pipeline, event_rx))
    }

    pub fn geometry(&self) -> StreamGeometry {
        self.geometry.clone()
    }

    pub fn control(&self) -> VideoControlHandle {
        VideoControlHandle {
            shared: self.shared.clone(),
        }
    }

    /// Stops streaming but leaves an isolated desktop running, so it can be reattached later.
    pub fn stop_keep_desktop(mut self) -> Option<KeptDesktop> {
        self.shutdown();
        self.screen.take_desktop()
    }

    fn shutdown(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.kick();
        self.screen.stop_capture();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        lock(&self.shared.encoder).encoder = None;
        self.screen.restore_settings();
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.shutdown();
        // Dropping `screen` afterwards ends a separate desktop.
    }
}

fn handle_captured_frame(shared: &Shared, frame: &CapturedFrame<'_>) {
    if shared.stopped() {
        return;
    }
    // The cursor travels separately from video, so it is handled even without new pixels.
    forward_cursor(shared, frame);
    if !frame.has_video_damage() {
        return;
    }

    let mut enc = lock(&shared.encoder);
    if shared.stopped() {
        return;
    }
    // While paused, frames are still kept (a cheap GPU copy) so that resuming shows the current
    // screen even if nothing changes afterwards.
    let send_now = !shared.paused() && lock(&shared.in_flight).has_room(Instant::now());
    let loaded = load_frame(&mut enc, frame, !send_now);
    let on_gpu = matches!(frame.pixels, CapturedPixels::Gpu(_));
    if on_gpu {
        gpu_buffer_read(loaded.is_ok());
    }
    if let Err(err) = loaded {
        warn!("Could not load captured frame: {err:#}");
        if on_gpu && !std::mem::replace(&mut enc.capture_failed, true) {
            let _ = shared.events.send(VideoEvent::CaptureEnded);
        }
        return;
    }
    enc.has_frame = true;
    enc.unsent = true;
    enc.unsent_capture_us = frame.capture_us;
    let coded = (enc.config.width, enc.config.height);
    enc.add_damage(&scale_damage(
        &frame.damage,
        (frame.width, frame.height),
        coded,
    ));
    if send_now {
        encode_and_send(shared, &mut enc, Purpose::Motion);
    } else {
        drop(enc);
        // The worker sends it as soon as there is room, unless a newer frame replaces it first.
        shared.kick();
    }
}

/// From the size of the screen to that of a smaller picture, with every pixel a change can reach.
fn scale_damage(damage: &[DamageRect], from: (u32, u32), to: (u32, u32)) -> Vec<DamageRect> {
    if to.0 >= from.0 && to.1 >= from.1 {
        return damage.to_vec();
    }
    let axis = |start: u16, len: u16, from: u32, to: u32| {
        let (start, end) = (u64::from(start), u64::from(start) + u64::from(len));
        let (from, to) = (u64::from(from), u64::from(to));
        let low = (start * to / from).saturating_sub(2);
        let high = ((end * to).div_ceil(from) + 2).min(to);
        (low as u16, high.saturating_sub(low) as u16)
    };
    let scaled = damage.iter().filter(|r| r.width > 0 && r.height > 0);
    scaled
        .map(|r| {
            let (x, width) = axis(r.x, r.width, from.0, to.0);
            let (y, height) = axis(r.y, r.height, from.1, to.1);
            DamageRect {
                x,
                y,
                width,
                height,
            }
        })
        .collect()
}

/// Copies the frame into the encoder, (re)opening it when the captured size changes.
fn load_frame(enc: &mut EncoderState, frame: &CapturedFrame<'_>, wait: bool) -> Result<()> {
    let size = enc.config.decoder.fit(frame.width, frame.height);
    if enc.encoder.as_ref().is_none_or(|e| e.dimensions() != size) {
        enc.config.width = size.0;
        enc.config.height = size.1;
        enc.encoder = None;
        enc.encoder = Some(open_encoder(enc.config.clone())?);
        enc.needs_keyframe = true;
        enc.unsent_damage.clear();
    }
    let Some(encoder) = enc.encoder.as_mut() else {
        anyhow::bail!("encoder is closed");
    };
    encoder.load(frame, wait)
}

/// Encodes the loaded frame and hands it to the network task.
fn encode_and_send(shared: &Shared, enc: &mut EncoderState, purpose: Purpose) {
    let purpose = if enc.needs_keyframe {
        Purpose::Keyframe
    } else {
        purpose
    };
    let link = lock(&shared.in_flight).link.quality;
    let total_px = enc.config.width as u64 * enc.config.height as u64;
    let changed_px = match purpose {
        Purpose::Motion => damaged_pixels(&enc.unsent_damage, total_px),
        Purpose::Keyframe | Purpose::Refine => total_px,
    };
    let mut choice = enc.policy.choose(purpose, changed_px, total_px, &link);
    if !enc.encoder.as_ref().is_some_and(|e| e.controls_regions()) {
        // Never coarser than either part needs to be.
        choice.qp = choice.qp.min(choice.background_qp);
        choice.background_qp = choice.qp;
    }
    let frame_id = enc.next_frame_id;
    let damage = if enc.unsent {
        std::mem::take(&mut enc.unsent_damage)
    } else {
        Vec::new()
    };
    // Repeats of an already sent picture are timed from now, not from its original capture.
    let capture_us = if enc.unsent {
        enc.unsent_capture_us
    } else {
        now_us()
    };
    let last_input_seq = shared.last_input_seq.load(Ordering::Relaxed);

    let Some(encoder) = enc.encoder.as_mut() else {
        return;
    };
    let result = encoder.encode(&EncodeRequest {
        force_keyframe: purpose == Purpose::Keyframe,
        pts: frame_id as i64,
        qp: choice.qp,
        background_qp: choice.background_qp,
        damage: if purpose == Purpose::Motion {
            &damage
        } else {
            &[]
        },
    });
    enc.unsent = false;
    let packet = match result {
        Ok(packet) if !packet.bitstream.is_empty() => packet,
        Ok(_) => {
            warn!("Encoder produced an empty frame");
            enc.needs_keyframe = true;
            return;
        }
        Err(err) => {
            // Start over with a fresh encoder on the next captured frame.
            warn!("Hardware encode failed, reopening encoder: {err:#}");
            enc.encoder = None;
            enc.has_frame = false;
            enc.needs_keyframe = true;
            return;
        }
    };

    let bytes = packet.bitstream.len();
    enc.policy
        .record(purpose, choice, changed_px, total_px, bytes);
    enc.next_frame_id += 1;
    let reference_frame_id = if packet.is_keyframe {
        0
    } else {
        enc.last_frame_id
    };
    enc.last_frame_id = frame_id;
    if packet.is_keyframe {
        enc.needs_keyframe = false;
    }
    let header = VideoFrameHeader {
        session_epoch: shared.session_epoch,
        frame_id,
        reference_frame_id,
        kind: match (packet.is_keyframe, purpose) {
            (true, _) => FrameKind::Keyframe,
            (false, Purpose::Refine) => FrameKind::Resharpen,
            (false, _) => FrameKind::Delta,
        },
        last_input_seq,
        capture_us,
        encode_done_us: now_us(),
        payload_len: bytes as u32,
        damage,
    };
    let now = Instant::now();
    lock(&shared.in_flight).insert(frame_id, bytes, now);
    let _ = shared.events.send(VideoEvent::EncodedFrame {
        header,
        bitstream: packet.bitstream,
    });
    if !enc.policy.needs_refinement(&link) {
        shared.schedule_refine(None);
    } else if purpose == Purpose::Refine {
        // Next step, as soon as this one has arrived.
        shared.schedule_refine(Some(now));
    } else if is_small_change(changed_px, total_px) {
        shared.ensure_refine(now + REFINE_DELAY);
    } else {
        shared.schedule_refine(Some(now + REFINE_DELAY));
    }
}

/// Sends whatever the capture thread could not: a frame held back while the network was busy, a
/// keyframe requested while the screen is still, and refinement passes. Sleeps otherwise.
fn worker_loop(shared: &Shared) {
    let mut deadline: Option<Instant> = None;
    loop {
        let mut wake = lock(&shared.wake);
        while !wake.pending && !shared.stopped() {
            let next = match (deadline, wake.refine_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let Some(next) = next else {
                wake = shared.wake_cv.wait(wake).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if next <= now {
                break;
            }
            wake = shared
                .wake_cv
                .wait_timeout(wake, next - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        wake.pending = false;
        let now = Instant::now();
        if wake.refine_at.is_some_and(|at| at <= now) {
            wake.refine_at = None;
            wake.refine_waiting = Some(now);
        }
        let refine_since = wake.refine_waiting;
        drop(wake);
        if shared.stopped() {
            return;
        }
        deadline = work_once(shared, refine_since);
    }
}

/// Returns when to look again even if nobody wakes us.
fn work_once(shared: &Shared, refine_since: Option<Instant>) -> Option<Instant> {
    let mut enc = lock(&shared.encoder);
    if shared.stopped() || shared.paused() || !enc.has_frame {
        return None;
    }
    let (room, idle, expiry) = {
        let mut f = lock(&shared.in_flight);
        (
            f.has_room(Instant::now()),
            f.frames.is_empty(),
            f.next_expiry(),
        )
    };
    if enc.unsent || enc.needs_keyframe {
        if !room {
            return expiry;
        }
        encode_and_send(shared, &mut enc, Purpose::Motion);
        return None;
    }
    let since = refine_since?;
    // Prefer an idle link so refinement never delays real changes, but do not let a permanent
    // small animation block it forever.
    if idle || (room && since.elapsed() > REFINE_PATIENCE) {
        encode_and_send(shared, &mut enc, Purpose::Refine);
        None
    } else {
        let patience = since + REFINE_PATIENCE;
        let retry = if patience > Instant::now() {
            Some(patience)
        } else {
            expiry
        };
        match (retry, expiry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

fn forward_cursor(shared: &Shared, frame: &CapturedFrame<'_>) {
    if let Some(cur) = frame.cursor {
        let converted = cur.bitmap.map(|bm| {
            let rgba = convert_cursor_to_rgba(
                bm.pixels,
                bm.width,
                bm.height,
                bm.stride,
                bm.format.is_bgra_order(),
                bm.format.is_opaque_alpha(),
            );
            (rgba, bm.width, bm.height, cur.hotspot_x, cur.hotspot_y)
        });
        let bm_ref = converted
            .as_ref()
            .map(|(rgba, w, h, hx, hy)| (rgba.as_slice(), *w, *h, *hx, *hy));

        let mut pointer = lock(&shared.pointer);
        let update = pointer.tracker.update(
            cur.x,
            cur.y,
            frame.width.max(1),
            frame.height.max(1),
            cur.visible,
            bm_ref,
        );
        match update {
            Ok((shape_opt, pos_opt)) => {
                if let Some(s) = shape_opt {
                    pointer.shape = Some(VideoEvent::CursorShape {
                        shape_id: s.shape_id,
                        width: s.width,
                        height: s.height,
                        hotspot_x: s.hotspot_x,
                        hotspot_y: s.hotspot_y,
                        is_text_ibeam: s.is_text_ibeam,
                        rgba_zstd: s.rgba_zstd,
                    });
                }
                if let Some(p) = pos_opt {
                    pointer.pos = Some(VideoEvent::CursorPos {
                        seq: p.seq,
                        norm_x: p.norm_x,
                        norm_y: p.norm_y,
                        shape_id: p.shape_id,
                        visible: p.visible,
                    });
                }
                shared.send_pointer(&mut pointer);
            }
            Err(err) => debug!("cursor tracking error: {err:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::EncodedPacket;
    use crate::frame::{CapturedCursor, CapturedCursorBitmap, CapturedPixels, PixelFormat};

    const W: u32 = 640;
    const H: u32 = 360;

    #[test]
    fn damage_follows_the_smaller_picture() {
        let rect = |x, y, width, height| DamageRect {
            x,
            y,
            width,
            height,
        };
        let d = [rect(100, 200, 10, 20), rect(3830, 2150, 10, 10)];
        let (big, half) = ((3840, 2160), (1920, 1080));
        assert_eq!(scale_damage(&d, big, big), d);
        assert_eq!(
            scale_damage(&d, big, half),
            [rect(48, 98, 9, 14), rect(1913, 1073, 7, 7)]
        );
    }

    #[test]
    fn in_flight_limits_frames_and_bytes_and_expires() {
        let t0 = Instant::now();
        let mut f = InFlight::default();
        f.link.max_frames = 3;
        f.link.max_bytes = 1000;
        f.link.ack_timeout = Duration::from_millis(500);
        f.insert(1, 100, t0);
        f.insert(2, 100, t0);
        assert!(f.has_room(t0));
        f.insert(3, 100, t0);
        assert!(!f.has_room(t0), "frame limit");
        f.ack(2);
        f.ack(2);
        assert_eq!(f.bytes, 200, "duplicate acks are harmless");
        f.insert(4, 900, t0 + Duration::from_millis(400));
        assert!(!f.has_room(t0 + Duration::from_millis(450)), "byte limit");
        // Frames 1 and 3 were never acknowledged. They must not block the stream forever.
        f.link.max_bytes = 2000;
        assert!(f.has_room(t0 + Duration::from_millis(600)));
        assert_eq!(f.frames.len(), 1);
    }

    #[test]
    fn stream_geometry_maps_output_coords_to_multi_monitor_desktop() {
        // Single monitor -> exact identity
        let single = StreamGeometry {
            logical_width: 1920,
            logical_height: 1080,
            coded_width: 1920,
            coded_height: 1080,
            output_x: 1080,
            output_y: 380,
            output_w: 1920,
            output_h: 1080,
            desktop_min_x: 1080,
            desktop_min_y: 380,
            desktop_w: 1920,
            desktop_h: 1080,
            selected_codec: VideoCodec::Hevc,
            efficiency_profile_active: true,
            backend_name: "vaapi-hevc",
            separate_desktop: None,
            desktop_resumed: false,
        };
        assert_eq!(single.map_normalized_to_desktop(0, 0), (0, 0));
        assert_eq!(
            single.map_normalized_to_desktop(32768, 16384),
            (32768, 16384)
        );
        assert_eq!(
            single.map_normalized_to_desktop(65535, 65535),
            (65535, 65535)
        );

        // Fold7 virtual output (1312x1456 at x=3000) beside HDMI-A-3 (1920x1080 at x=1080)
        let dual = StreamGeometry {
            logical_width: 1312,
            logical_height: 1456,
            coded_width: 1968,
            coded_height: 2184,
            output_x: 3000,
            output_y: 380,
            output_w: 1312,
            output_h: 1456,
            desktop_min_x: 1080,
            desktop_min_y: 380,
            desktop_w: 3232,
            desktop_h: 1456,
            selected_codec: VideoCodec::Hevc,
            efficiency_profile_active: true,
            backend_name: "vaapi-hevc",
            separate_desktop: None,
            desktop_resumed: false,
        };
        // Left edge of Virtual-Pane-Virtual is 1920/3232 = 59.406% across combined desktop
        let (left_x, top_y) = dual.map_normalized_to_desktop(0, 0);
        assert!((left_x as i32 - 38932).abs() <= 2);
        assert_eq!(top_y, 0);
        assert_eq!(dual.map_normalized_to_desktop(65535, 65535), (65535, 65535));
    }

    /// Stands in where there is no GPU. Records what it was asked for.
    #[derive(Default)]
    struct FakeEncoder {
        regions: bool,
        asked: Arc<Mutex<Vec<(u8, u8)>>>,
    }

    impl VideoEncoder for FakeEncoder {
        fn backend_name(&self) -> &'static str {
            "fake"
        }
        fn dimensions(&self) -> (u32, u32) {
            (W, H)
        }
        fn controls_regions(&self) -> bool {
            self.regions
        }
        fn load(&mut self, _: &CapturedFrame<'_>, _: bool) -> Result<()> {
            Ok(())
        }
        fn encode(&mut self, req: &EncodeRequest<'_>) -> Result<EncodedPacket> {
            lock(&self.asked).push((req.qp, req.background_qp));
            Ok(EncodedPacket {
                bitstream: vec![0; 200_000 >> (req.qp / 6)].into(),
                is_keyframe: req.force_keyframe,
            })
        }
    }

    /// The real one if this PC has it.
    fn any_encoder(cfg: EncoderConfig) -> Box<dyn VideoEncoder> {
        #[cfg(target_os = "linux")]
        if crate::linux::gpu::default_render_node().exists() {
            return open_encoder(cfg).unwrap();
        }
        let _ = cfg;
        Box::new(FakeEncoder {
            regions: true,
            ..FakeEncoder::default()
        })
    }

    struct Rig {
        shared: Arc<Shared>,
        ctrl: VideoControlHandle,
        rx: mpsc::UnboundedReceiver<VideoEvent>,
        worker: Option<JoinHandle<()>>,
        capture_us: u64,
    }

    impl Rig {
        fn new() -> Self {
            Self::with(any_encoder)
        }

        fn with(open: impl FnOnce(EncoderConfig) -> Box<dyn VideoEncoder>) -> Self {
            let cfg = EncoderConfig {
                width: W,
                height: H,
                ..EncoderConfig::default()
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let encoder = open(cfg.clone());
            let shared = Arc::new(Shared::new(7, cfg, Some(encoder), tx));
            let ctrl = VideoControlHandle {
                shared: shared.clone(),
            };
            let s = shared.clone();
            let worker = Some(thread::spawn(move || worker_loop(&s)));
            Self {
                shared,
                ctrl,
                rx,
                worker,
                capture_us: 0,
            }
        }

        /// Delivers a frame whose content depends on `seed`.
        fn capture(&mut self, seed: u32, damage: DamageRect) {
            self.capture_us += 1000;
            let px: Vec<u8> = (0..W * H)
                .flat_map(|i| {
                    let v = ((i.wrapping_mul(2654435761).wrapping_add(seed * 77_777)) >> 25) as u8;
                    [v, v, v, 255]
                })
                .collect();
            handle_captured_frame(
                &self.shared,
                &CapturedFrame {
                    capture_us: self.capture_us,
                    pts_ns: 0,
                    seq: 0,
                    width: W,
                    height: H,
                    format: PixelFormat::Bgrx,
                    pixels: CapturedPixels::Cpu {
                        data: &px,
                        stride: W * 4,
                    },
                    has_damage_meta: true,
                    damage: vec![damage],
                    cursor: None,
                },
            );
        }

        /// Delivers a cursor-only update: a 4x4 pointer of one colour.
        fn point(&mut self, x: i32, shade: u8) {
            self.capture_us += 1000;
            let px = [shade, shade, shade, 255].repeat(16);
            handle_captured_frame(
                &self.shared,
                &CapturedFrame {
                    capture_us: self.capture_us,
                    pts_ns: 0,
                    seq: 0,
                    width: W,
                    height: H,
                    format: PixelFormat::Bgrx,
                    pixels: CapturedPixels::None,
                    has_damage_meta: true,
                    damage: Vec::new(),
                    cursor: Some(CapturedCursor {
                        id: 1,
                        x,
                        y: 0,
                        hotspot_x: 0,
                        hotspot_y: 0,
                        visible: true,
                        bitmap: Some(CapturedCursorBitmap {
                            format: PixelFormat::Bgra,
                            width: 4,
                            height: 4,
                            stride: 16,
                            pixels: &px,
                        }),
                    }),
                },
            );
        }

        /// The pointer events waiting to be sent, as `(shape_id, None)` for a shape and
        /// `(shape_id, Some(norm_x))` for a position.
        fn cursor_events(&mut self) -> Vec<(u32, Option<u16>)> {
            std::iter::from_fn(|| self.rx.try_recv().ok())
                .filter_map(|e| match e {
                    VideoEvent::CursorShape { shape_id, .. } => Some((shape_id, None)),
                    VideoEvent::CursorPos {
                        shape_id, norm_x, ..
                    } => Some((shape_id, Some(norm_x))),
                    _ => None,
                })
                .collect()
        }

        fn next(&mut self, within_ms: u64) -> Option<VideoFrameHeader> {
            let end = Instant::now() + Duration::from_millis(within_ms);
            loop {
                match self.rx.try_recv() {
                    Ok(VideoEvent::EncodedFrame { header, .. }) => return Some(header),
                    Ok(_) => {}
                    Err(_) if Instant::now() > end => return None,
                    Err(_) => thread::sleep(Duration::from_millis(1)),
                }
            }
        }

        /// Acknowledges everything until the picture is sharp and the stream goes quiet.
        fn settle(&mut self) -> Vec<VideoFrameHeader> {
            let mut seen = Vec::new();
            while let Some(h) = self.next(250) {
                self.ctrl.on_frame_ack(h.frame_id);
                seen.push(h);
            }
            seen
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.shared.stopped.store(true, Ordering::SeqCst);
            self.shared.kick();
            self.worker.take().unwrap().join().unwrap();
        }
    }

    const FULL: DamageRect = DamageRect {
        x: 0,
        y: 0,
        width: W as u16,
        height: H as u16,
    };
    const SMALL: DamageRect = DamageRect {
        x: 16,
        y: 16,
        width: 64,
        height: 16,
    };

    #[test]
    fn settles_sharp_then_goes_silent() {
        let mut rig = Rig::new();
        rig.ctrl.set_last_input_seq(99);
        rig.capture(1, FULL);
        let frames = rig.settle();
        assert_eq!(frames[0].kind, FrameKind::Keyframe);
        assert_eq!(frames[0].last_input_seq, 99);
        assert_eq!(
            frames.last().unwrap().kind,
            FrameKind::Resharpen,
            "keyframes get refined too"
        );
        for pair in frames.windows(2) {
            assert_eq!(pair[1].reference_frame_id, pair[0].frame_id);
        }
        assert!(
            rig.next(300).is_none(),
            "a static desktop must send nothing"
        );
    }

    #[test]
    fn encoder_without_regions_gets_the_finer_qp_for_everything() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut rigs = [false, true].map(|regions| {
            let asked = Arc::clone(&asked);
            Rig::with(|_| Box::new(FakeEncoder { regions, asked }))
        });
        let mut runs = rigs.iter_mut().map(|rig| {
            rig.capture(1, FULL);
            rig.next(200).unwrap();
            rig.capture(2, SMALL);
            rig.next(200).unwrap();
            std::mem::take(&mut *lock(&asked))
        });
        let (without, with) = (runs.next().unwrap(), runs.next().unwrap());
        assert!(with[1].0 < with[1].1, "{with:?}");
        assert_eq!(without[1], (with[1].0, with[1].0));
    }

    #[test]
    fn newest_frame_is_sent_once_the_network_frees_up() {
        let mut rig = Rig::new();
        rig.capture(1, FULL);
        rig.settle();
        rig.ctrl.update_link(LinkState {
            max_frames: 2,
            ack_timeout: Duration::from_secs(30),
            ..LinkState::default()
        });
        for seed in 2..=6 {
            rig.capture(seed, SMALL);
        }
        let a = rig.next(100).unwrap();
        let _b = rig.next(100).unwrap();
        assert!(rig.next(50).is_none(), "window is full");
        rig.ctrl.on_frame_ack(a.frame_id);
        let last = rig
            .next(200)
            .expect("held-back frame must be sent without new screen activity");
        assert_eq!(
            last.capture_us, rig.capture_us,
            "and it must be the newest one"
        );
    }

    #[test]
    fn missing_acks_delay_but_never_freeze() {
        let mut rig = Rig::new();
        rig.ctrl.update_link(LinkState {
            max_frames: 2,
            ack_timeout: Duration::from_millis(200),
            ..LinkState::default()
        });
        for seed in 1..=4 {
            rig.capture(seed, FULL);
        }
        let mut newest = 0;
        while let Some(h) = rig.next(500) {
            newest = newest.max(h.capture_us);
            if newest >= rig.capture_us {
                break;
            }
        }
        assert_eq!(newest, rig.capture_us);
    }

    #[test]
    fn pointer_changes_during_a_pause_arrive_on_resume() {
        let mut rig = Rig::new();
        rig.point(0, 10);
        let before = rig.cursor_events();
        assert_eq!(before.len(), 2, "{before:?}");

        rig.ctrl.set_paused(true);
        rig.point(100, 20);
        rig.point(W as i32 - 1, 30);
        assert_eq!(rig.cursor_events(), [], "nothing is sent while paused");

        // Only the newest shape and position count, and the pointer need not move again.
        rig.ctrl.set_paused(false);
        let after = rig.cursor_events();
        assert_eq!(after.len(), 2, "{after:?}");
        let (shape, None) = after[0] else {
            panic!("the shape must come before the position: {after:?}");
        };
        assert_ne!(shape, before[0].0);
        assert_eq!(after[1], (shape, Some(u16::MAX)));

        // Nothing is repeated later.
        rig.point(W as i32 - 1, 30);
        assert_eq!(rig.cursor_events(), []);
    }

    #[test]
    fn static_screen_answers_keyframe_requests_and_resume() {
        let mut rig = Rig::new();
        rig.capture(1, FULL);
        rig.settle();
        rig.ctrl.request_keyframe();
        assert_eq!(rig.next(200).unwrap().kind, FrameKind::Keyframe);

        rig.ctrl.set_paused(true);
        rig.capture(2, FULL);
        assert!(rig.next(150).is_none(), "paused");
        rig.ctrl.set_paused(false);
        assert_eq!(rig.next(200).unwrap().kind, FrameKind::Keyframe);
    }
}
