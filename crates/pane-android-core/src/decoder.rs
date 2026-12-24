//! Feeds the hardware decoder from one thread, without polling: network frames, decoder callbacks
//! and surface changes all arrive as messages.
//!
//! Rules that keep the stream alive: every frame is acknowledged exactly once, whether it was shown
//! or not; and whenever pictures were skipped, nothing is decoded until the next keyframe, which is
//! asked for.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use pane_client::{Feedback, Frame, StreamConfig, VideoSink};
use pane_proto::FrameKind;
use tracing::{info, warn};

const KEYFRAME_INTERVAL: Duration = Duration::from_millis(300);
/// Give up on a codec after this many failures in a row without a single picture.
const MAX_FAILURES: u32 = 3;

/// A picture is due much sooner. Some decoders only give one back when the next frame arrives, and
/// a still screen sends none.
const LATE: Duration = Duration::from_millis(250);
/// No decoder takes this long.
const STUCK: Duration = Duration::from_millis(1500);

pub enum CodecEvent {
    /// An input buffer became free.
    Input(usize),
    /// A picture is ready: buffer and the time it was queued with.
    Output(usize, u64),
    Error(i32),
}

pub enum Msg<W> {
    /// The sender is told when the old surface is no longer in use.
    Window(Option<W>, mpsc::SyncSender<()>),
    /// These begin with the number of the session they are from.
    Configure(u32, StreamConfig, Box<dyn Reply>),
    Frame(u32, Frame),
    End(u32),
    /// From the codec opened with this generation number.
    Codec(u32, CodecEvent),
}

/// The part of [`Feedback`] used here.
pub trait Reply: Send {
    fn done(&self, frame: &Frame, decode: Option<Duration>);
    fn request_keyframe(&self);
    fn codec_unsupported(&self);
}

impl Reply for Feedback {
    fn done(&self, frame: &Frame, decode: Option<Duration>) {
        Feedback::done(self, &frame.header, frame.arrival, decode);
    }
    fn request_keyframe(&self) {
        Feedback::request_keyframe(self);
    }
    fn codec_unsupported(&self) {
        Feedback::codec_unsupported(self);
    }
}

/// A platform decoder. Its callbacks send [`Msg::Codec`]. Stopped by dropping it.
pub trait Backend: Sized + Send {
    type Window: Send;
    fn open(
        config: &StreamConfig,
        window: &Self::Window,
        generation: u32,
        tx: mpsc::Sender<Msg<Self::Window>>,
    ) -> Result<Self>;
    fn set_window(&mut self, window: &Self::Window) -> Result<()>;
    fn queue(&mut self, index: usize, data: &[u8], time_us: u64, keyframe: bool) -> Result<()>;
    fn release(&mut self, index: usize, show: bool) -> Result<()>;
}

/// Handle to the decoder thread.
pub struct Decoder<W> {
    tx: mpsc::Sender<Msg<W>>,
    sessions: AtomicU32,
}

/// What one session shows its video with. Ignored once a newer session shows something: the old one
/// may still be saying goodbye then.
pub struct Sink<W> {
    tx: mpsc::Sender<Msg<W>>,
    session: u32,
}

impl<W: Send + 'static> Decoder<W> {
    pub fn spawn<B: Backend<Window = W> + 'static>() -> Self {
        let (tx, rx) = mpsc::channel();
        let worker = Worker::<B>::new(tx.clone());
        std::thread::Builder::new()
            .name("pane-decode".into())
            .spawn(move || worker.run(&rx))
            .expect("spawn decoder thread");
        Self {
            tx,
            sessions: AtomicU32::new(0),
        }
    }

    pub fn session(&self) -> Sink<W> {
        Sink {
            tx: self.tx.clone(),
            session: self.sessions.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    /// Returns once the previous window is no longer used, as Android requires.
    pub fn set_window(&self, window: Option<W>) {
        let (done, wait) = mpsc::sync_channel(1);
        if self.tx.send(Msg::Window(window, done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(2));
        }
    }
}

impl<W: Send + 'static> VideoSink for Sink<W> {
    fn configure(&self, config: StreamConfig, feedback: Feedback) {
        let _ = self
            .tx
            .send(Msg::Configure(self.session, config, Box::new(feedback)));
    }
    fn frame(&self, frame: Frame) {
        let _ = self.tx.send(Msg::Frame(self.session, frame));
    }
    fn end(&self) {
        let _ = self.tx.send(Msg::End(self.session));
    }
}

struct Worker<B: Backend> {
    tx: mpsc::Sender<Msg<B::Window>>,
    /// Declared before `window`: it must be gone before the window is released.
    codec: Option<B>,
    window: Option<B::Window>,
    stream: Option<(StreamConfig, Box<dyn Reply>)>,
    /// The newest one that has shown something.
    session: u32,
    generation: u32,
    failures: u32,
    free_inputs: VecDeque<usize>,
    /// Waiting for a free input buffer.
    waiting: VecDeque<Frame>,
    decoding: BTreeMap<u64, (Frame, Instant)>,
    ready: Vec<(usize, u64)>,
    needs_keyframe: bool,
    keyframe_asked: Option<Instant>,
    /// Some of this stream's frames were not decoded, so a new codec needs a new keyframe.
    missed_frames: bool,
    /// When the codec last did something, or got something to do.
    progress: Instant,
    watch: Watch,
}

/// What is known about a codec that has not given back everything it got.
#[derive(Clone, Copy, PartialEq)]
enum Watch {
    Waiting,
    /// Another frame was asked for, to push the last picture out.
    Pushed,
    /// That worked. What is left inside looks the same as what is shown.
    Settled,
}

impl<B: Backend> Worker<B> {
    fn new(tx: mpsc::Sender<Msg<B::Window>>) -> Self {
        Self {
            tx,
            codec: None,
            window: None,
            stream: None,
            session: 0,
            generation: 0,
            failures: 0,
            free_inputs: VecDeque::new(),
            waiting: VecDeque::new(),
            decoding: BTreeMap::new(),
            ready: Vec::new(),
            needs_keyframe: true,
            keyframe_asked: None,
            missed_frames: false,
            progress: Instant::now(),
            watch: Watch::Waiting,
        }
    }

    fn run(mut self, rx: &mpsc::Receiver<Msg<B::Window>>) {
        loop {
            let msg = match self.look_again() {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(Into::into),
            };
            match msg {
                Ok(msg) => self.handle(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => self.watch(Instant::now()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // Take everything that is there already, so that only the newest picture is shown.
            while let Ok(msg) = rx.try_recv() {
                self.handle(msg);
            }
            self.show_newest();
        }
    }

    /// When to check on the codec, if it owes a picture.
    fn look_again(&self) -> Option<Instant> {
        if self.codec.is_none() || (self.decoding.is_empty() && self.waiting.is_empty()) {
            return None;
        }
        match self.watch {
            Watch::Waiting => Some(self.progress + LATE),
            Watch::Pushed => Some(self.progress + STUCK),
            Watch::Settled => None,
        }
    }

    fn watch(&mut self, now: Instant) {
        if self.look_again().is_none_or(|at| at > now) {
            return;
        }
        if self.watch == Watch::Pushed {
            return self.fail("no picture");
        }
        self.watch = Watch::Pushed;
        info!("Decoder holds a picture back, asking for a new one");
        if let Some((_, reply)) = &self.stream {
            reply.request_keyframe();
        }
    }

    fn handle(&mut self, msg: Msg<B::Window>) {
        match msg {
            Msg::Window(window, done) => {
                self.set_window(window);
                let _ = done.try_send(());
            }
            Msg::Configure(session, ..) | Msg::Frame(session, _) | Msg::End(session)
                if session < self.session => {}
            Msg::Configure(session, config, reply) => {
                self.session = session;
                self.close();
                self.stream = Some((config, reply));
                self.failures = 0;
                self.missed_frames = false;
                self.open();
            }
            Msg::Frame(_, frame) => self.frame(frame),
            Msg::End(_) => {
                self.close();
                self.stream = None;
            }
            Msg::Codec(generation, event) if generation == self.generation => {
                let Some(codec) = &mut self.codec else { return };
                match event {
                    CodecEvent::Input(index) => {
                        self.free_inputs.push_back(index);
                        self.feed();
                    }
                    CodecEvent::Output(index, time) => {
                        // Only the newest picture is worth showing.
                        if let Some((older, _)) = self.ready.last().copied()
                            && codec.release(older, false).is_err()
                        {
                            return self.fail("release");
                        }
                        self.ready.push((index, time));
                    }
                    CodecEvent::Error(code) => self.fail(&format!("error {code}")),
                }
            }
            Msg::Codec(..) => {}
        }
    }

    fn set_window(&mut self, window: Option<B::Window>) {
        match (window, self.codec.as_mut()) {
            (Some(window), Some(codec)) => {
                if codec.set_window(&window).is_ok() {
                    self.window = Some(window);
                } else {
                    self.close();
                    self.window = Some(window);
                    self.open();
                }
            }
            (Some(window), None) => {
                self.window = Some(window);
                self.open();
            }
            (None, _) => {
                self.close();
                self.window = None;
            }
        }
    }

    fn open(&mut self) {
        let (Some((config, reply)), Some(window)) = (&self.stream, &self.window) else {
            return;
        };
        self.generation += 1;
        match B::open(config, window, self.generation, self.tx.clone()) {
            Ok(codec) => {
                info!(?config, "Decoder started");
                self.codec = Some(codec);
                self.watch = Watch::Waiting;
                self.needs_keyframe = true;
                // The keyframe sent with a new stream may have come before the surface did.
                if self.missed_frames {
                    self.keyframe_asked = None;
                    self.ask_for_keyframe();
                }
            }
            Err(err) => {
                warn!("Decoder failed to start: {err:#}");
                reply.codec_unsupported();
            }
        }
    }

    /// Stops the codec and gives back every frame it had.
    fn close(&mut self) {
        self.codec = None;
        self.free_inputs.clear();
        self.ready.clear();
        self.needs_keyframe = true;
        self.missed_frames = true;
        let frames = std::mem::take(&mut self.decoding)
            .into_values()
            .map(|(f, _)| f);
        for frame in frames.chain(std::mem::take(&mut self.waiting)) {
            if let Some((_, reply)) = &self.stream {
                reply.done(&frame, None);
            }
        }
    }

    fn fail(&mut self, what: &str) {
        warn!("Decoder failed: {what}");
        self.failures += 1;
        self.close();
        if self.failures >= MAX_FAILURES {
            if let Some((_, reply)) = &self.stream {
                reply.codec_unsupported();
            }
            return;
        }
        self.missed_frames = true;
        self.open();
    }

    fn ask_for_keyframe(&mut self) {
        let now = Instant::now();
        if self
            .keyframe_asked
            .is_some_and(|at| now - at < KEYFRAME_INTERVAL)
        {
            return;
        }
        self.keyframe_asked = Some(now);
        if let Some((_, reply)) = &self.stream {
            reply.request_keyframe();
        }
    }

    fn frame(&mut self, frame: Frame) {
        let Some((_, reply)) = &self.stream else {
            return;
        };
        let keyframe = frame.header.kind == FrameKind::Keyframe;
        if self.codec.is_none() || (self.needs_keyframe && !keyframe) {
            reply.done(&frame, None);
            self.needs_keyframe = true;
            self.missed_frames = true;
            if self.codec.is_some() {
                self.ask_for_keyframe();
            }
            return;
        }
        self.needs_keyframe = false;
        if self.decoding.is_empty() && self.waiting.is_empty() {
            self.progress = Instant::now();
        }
        // Others show nothing new.
        if frame.header.kind == FrameKind::Delta {
            self.watch = Watch::Waiting;
        }
        self.waiting.push_back(frame);
        self.feed();
    }

    fn feed(&mut self) {
        while let Some(codec) = &mut self.codec {
            if self.waiting.is_empty() || self.free_inputs.is_empty() {
                return;
            }
            let (Some(frame), Some(index)) =
                (self.waiting.pop_front(), self.free_inputs.pop_front())
            else {
                return;
            };
            let id = frame.header.frame_id;
            let keyframe = frame.header.kind == FrameKind::Keyframe;
            let queued = codec.queue(index, &frame.payload, id, keyframe);
            self.decoding.insert(id, (frame, Instant::now()));
            if let Err(err) = queued {
                self.fail(&format!("{err:#}"));
            }
        }
    }

    fn show_newest(&mut self) {
        let ready = std::mem::take(&mut self.ready);
        let Some(&(newest, last_id)) = ready.last() else {
            return;
        };
        let Some(codec) = &mut self.codec else { return };
        if codec.release(newest, true).is_err() {
            return self.fail("show");
        }
        self.failures = 0;
        let now = Instant::now();
        self.progress = now;
        if self.watch == Watch::Pushed {
            self.watch = Watch::Settled;
        }
        // Pictures come out in order, so anything older is finished too.
        let later = self.decoding.split_off(&(last_id + 1));
        let finished = std::mem::replace(&mut self.decoding, later);
        if let Some((_, reply)) = &self.stream {
            for (frame, queued) in finished.into_values() {
                reply.done(&frame, Some(now - queued));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pane_client::Arrival;
    use pane_proto::{VideoCodec, VideoFrameHeader};
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<String>>>;

    /// Calls are recorded in a log which the window carries along.
    struct Fake(Log);
    impl Backend for Fake {
        type Window = (Log, bool);
        fn open(
            _: &StreamConfig,
            w: &(Log, bool),
            g: u32,
            _: mpsc::Sender<Msg<(Log, bool)>>,
        ) -> Result<Self> {
            anyhow::ensure!(w.1, "broken");
            w.0.lock().unwrap().push(format!("open {g}"));
            Ok(Self(w.0.clone()))
        }
        fn set_window(&mut self, _: &(Log, bool)) -> Result<()> {
            self.0.lock().unwrap().push("window".into());
            Ok(())
        }
        fn queue(&mut self, i: usize, data: &[u8], t: u64, key: bool) -> Result<()> {
            self.0.lock().unwrap().push(format!("queue {i} {t} {key}"));
            anyhow::ensure!(data != b"bad", "bad frame");
            Ok(())
        }
        fn release(&mut self, i: usize, show: bool) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {i}", if show { "show" } else { "skip" }));
            Ok(())
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push("close".into());
        }
    }
    impl Reply for Log {
        fn done(&self, f: &Frame, decode: Option<Duration>) {
            let how = if decode.is_some() { "ok" } else { "drop" };
            self.lock()
                .unwrap()
                .push(format!("{how} {}", f.header.frame_id));
        }
        fn request_keyframe(&self) {
            self.lock().unwrap().push("keyframe!".into());
        }
        fn codec_unsupported(&self) {
            self.lock().unwrap().push("unsupported".into());
        }
    }

    struct Rig {
        worker: Worker<Fake>,
        log: Log,
    }

    impl Rig {
        fn new() -> Self {
            let (tx, _) = mpsc::channel();
            Self {
                worker: Worker::new(tx),
                log: Log::default(),
            }
        }
        fn window(&mut self, on: bool) {
            let w = on.then(|| (self.log.clone(), true));
            self.worker.handle(Msg::Window(w, mpsc::sync_channel(1).0));
        }
        fn configure(&mut self) {
            self.configure_for(1);
        }
        fn configure_for(&mut self, session: u32) {
            let config = StreamConfig {
                epoch: 1,
                codec: VideoCodec::Hevc,
                width: 10,
                height: 10,
            };
            self.worker
                .handle(Msg::Configure(session, config, Box::new(self.log.clone())));
        }
        fn frame(&mut self, id: u64, key: bool, data: &'static [u8]) {
            self.worker.handle(Msg::Frame(
                self.worker.session,
                Frame {
                    header: VideoFrameHeader {
                        session_epoch: 1,
                        frame_id: id,
                        reference_frame_id: id - 1,
                        kind: if key {
                            FrameKind::Keyframe
                        } else {
                            FrameKind::Delta
                        },
                        last_input_seq: 0,
                        capture_us: 0,
                        encode_done_us: 0,
                        payload_len: data.len() as u32,
                        damage: vec![],
                    },
                    payload: data.into(),
                    arrival: Arrival::default(),
                },
            ));
        }
        fn codec(&mut self, e: CodecEvent) {
            self.worker.handle(Msg::Codec(self.worker.generation, e));
        }
        fn expect(&mut self, want: &[&str]) {
            self.worker.show_newest();
            assert_eq!(std::mem::take(&mut *self.log.lock().unwrap()), want);
        }
    }

    #[test]
    fn frames_wait_for_buffers_and_only_the_newest_is_shown() {
        let mut r = Rig::new();
        r.window(true);
        r.configure();
        r.expect(&["open 1"]);
        r.frame(1, true, b"k");
        r.frame(2, false, b"d");
        r.expect(&[]);
        r.codec(CodecEvent::Input(7));
        r.codec(CodecEvent::Input(8));
        r.expect(&["queue 7 1 true", "queue 8 2 false"]);
        r.codec(CodecEvent::Output(0, 1));
        r.codec(CodecEvent::Output(1, 2));
        r.expect(&["skip 0", "show 1", "ok 1", "ok 2"]);
        // A callback of a codec that is gone.
        r.worker.handle(Msg::Codec(0, CodecEvent::Output(5, 9)));
        r.expect(&[]);
    }

    #[test]
    fn frames_without_surface_are_acknowledged_and_a_keyframe_follows() {
        let mut r = Rig::new();
        r.configure();
        r.frame(1, true, b"k");
        r.frame(2, false, b"d");
        r.expect(&["drop 1", "drop 2"]);
        r.window(true);
        r.expect(&["open 1", "keyframe!"]);
        r.frame(3, false, b"d");
        r.expect(&["drop 3"]);
        r.codec(CodecEvent::Input(0));
        r.frame(4, true, b"k");
        r.expect(&["queue 0 4 true"]);
        r.window(false);
        r.expect(&["close", "drop 4"]);
        r.window(true);
        r.frame(5, false, b"d");
        // At once: a still screen sends nothing by itself.
        r.expect(&["open 2", "keyframe!", "drop 5"]);
    }

    #[test]
    fn errors_restart_the_codec_then_give_up() {
        let mut r = Rig::new();
        r.window(true);
        r.configure();
        r.expect(&["open 1"]);
        for id in 1..=2 {
            r.codec(CodecEvent::Input(0));
            r.frame(id, true, b"bad");
            r.expect(&[
                &format!("queue 0 {id} true"),
                "close",
                &format!("drop {id}"),
                &format!("open {}", id + 1),
                "keyframe!",
            ]);
        }
        r.codec(CodecEvent::Error(-1));
        r.expect(&["close", "unsupported"]);
    }

    #[test]
    fn a_picture_that_is_held_back_gets_pushed_out() {
        let mut r = Rig::new();
        r.window(true);
        r.configure();
        for i in 0..4 {
            r.codec(CodecEvent::Input(i));
        }
        r.frame(1, true, b"k");
        r.expect(&["open 1", "queue 0 1 true"]);
        let start = Instant::now();
        r.worker.watch(start + LATE / 2);
        r.expect(&[]);
        r.worker.watch(start + LATE * 2);
        r.expect(&["keyframe!"]);
        r.frame(2, true, b"k");
        r.codec(CodecEvent::Output(0, 1));
        r.expect(&["queue 1 2 true", "show 0", "ok 1"]);
        // The second looks the same, so there is no need to ask for a third.
        assert!(r.worker.look_again().is_none());
        r.frame(3, false, b"d");
        r.codec(CodecEvent::Output(1, 2));
        r.expect(&["queue 2 3 false", "show 1", "ok 2"]);
        r.worker.watch(Instant::now() + LATE * 2);
        r.expect(&["keyframe!"]);
    }

    #[test]
    fn a_codec_that_hangs_is_replaced() {
        let mut r = Rig::new();
        r.window(true);
        r.configure();
        r.codec(CodecEvent::Input(0));
        r.frame(1, true, b"k");
        r.expect(&["open 1", "queue 0 1 true"]);
        r.worker.watch(Instant::now() + LATE * 2);
        r.worker.watch(Instant::now() + STUCK * 2);
        r.expect(&["keyframe!", "close", "drop 1", "open 2", "keyframe!"]);
    }

    #[test]
    fn an_old_session_cannot_end_a_new_one() {
        let mut r = Rig::new();
        r.window(true);
        r.configure_for(1);
        r.configure_for(2);
        r.expect(&["open 1", "close", "open 2"]);
        r.worker.handle(Msg::End(1));
        r.configure_for(1);
        r.expect(&[]);
        r.worker.handle(Msg::End(2));
        r.expect(&["close"]);
    }

    #[test]
    fn missing_codec_is_reported() {
        let mut r = Rig::new();
        r.worker.handle(Msg::Window(
            Some((r.log.clone(), false)),
            mpsc::sync_channel(1).0,
        ));
        r.configure();
        r.expect(&["unsupported"]);
    }
}
