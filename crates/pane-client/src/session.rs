use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pane_proto::{
    ClientHello, ControlMessage, Datagram, Decoder, DisplayPreference, FrameAck, PROTOCOL_VERSION,
    ServerHello, SessionErrorKind, VideoCodec, VideoFrameHeader,
};
use pane_transport::pairing::{commit_to, pairing_code, pairing_nonce};
use pane_transport::{
    CLOSE_NORMAL, CLOSE_REPLACED, CLOSE_SHUTDOWN, CLOSE_UNAUTHORIZED, CLOSE_VERSION,
    FrameAssembler, Identity, ReceivedFrame, clip, make_client_endpoint, read_control, repair,
    write_control,
};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::cursor::decode_cursor_rgba;
use crate::order::{Arrival, Frame, FrameOrder, Ready};
use crate::stats::{Stats, StatsTracker};

/// How long an address gets before the next one is tried alongside it.
const ADDRESS_STAGGER: Duration = Duration::from_millis(250);
/// QUIC repeats a lost first packet after 1, 3 and 7 seconds. A route that is only just coming
/// up (Tailscale after a change of network) is noticed sooner by knocking more often.
const KNOCK_INTERVAL: Duration = Duration::from_millis(500);
/// Keeps the number of attempts at one address that are under way small.
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2500);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// QUIC waits ever longer between attempts, so after a loss it is quicker to start afresh.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the other addresses get once something at one of them has turned out not to be the PC.
const REFUSED_TIMEOUT: Duration = Duration::from_secs(3);
const BETTER_ROUTE_TIMEOUT: Duration = Duration::from_secs(8);
/// How long to keep trying after an established session is lost.
const RECONNECT_FOR: Duration = Duration::from_secs(90);

pub struct ClientConfig {
    /// Every address the PC may have, most preferred first. One with a port of its own is hearsay from
    /// the network: it is tried as well, but whatever answers there says nothing about the PC.
    pub addresses: Vec<String>,
    pub port: u16,
    pub host_fingerprint: [u8; 32],
    pub identity: Identity,
    pub device_name: String,
    /// Best first.
    pub decoders: Vec<Decoder>,
    pub display: DisplayPreference,
    pub mirror_output: Option<String>,
    pub pair_token: Option<String>,
    /// The user has made sure that this key belongs to their PC. If not, the session ends with
    /// [`EndReason::Unconfirmed`] once the PC would let this device in, and nothing is exchanged.
    pub known: bool,
    /// Where desktop sound goes, and whether to ask for it from the start.
    pub audio: Option<Arc<dyn AudioSink>>,
    pub audio_on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The user ended the session.
    Closed,
    /// None of the addresses answered.
    Unreachable,
    /// Something answered, but with a different certificate than the paired PC.
    WrongHost,
    NotAuthorized,
    VersionMismatch,
    /// Another device took over.
    Replaced,
    /// The PC ended the session or could not provide a picture.
    HostError,
    /// The PC lets this device in, but the user has not said that it is theirs.
    Unconfirmed,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Waiting for someone at the PC to compare `code` and allow this device.
    AwaitingApproval {
        code: String,
    },
    /// A stream begins: after connecting, reconnecting or changing the display.
    Streaming(ServerHello),
    /// The connection was lost; the session continues by itself if it can be restored.
    Reconnecting,
    Ended {
        reason: EndReason,
        message: String,
    },
    CursorShape {
        shape_id: u32,
        width: u16,
        height: u16,
        hotspot_x: i16,
        hotspot_y: i16,
        is_text_ibeam: bool,
        rgba: Vec<u8>,
    },
    CursorMoved {
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        shape_id: u32,
        visible: bool,
    },
    Focus {
        generation: u32,
        editable: bool,
        purpose: pane_proto::InputPurpose,
        caret: Option<pane_proto::DamageRect>,
        /// Why what is on the screen only takes input on the PC, for display.
        notice: Option<String>,
    },
    Clipboard(String),
    /// Copied on the PC. [`Client::image`] gets it.
    ClipboardImage {
        id: u32,
        mime: String,
    },
    Network {
        relayed: bool,
        label: String,
    },
}

pub trait Events: Send + Sync + 'static {
    fn on_event(&self, event: ClientEvent);

    /// The PC wants an image that was announced to it. May block.
    fn read_image(&self, _id: u32) -> Option<Vec<u8>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub epoch: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
}

/// Receives frames in decoding order. Must eventually call [`Feedback::done`] for each one.
pub trait VideoSink: Send + Sync + 'static {
    fn configure(&self, config: StreamConfig, feedback: Feedback);
    fn frame(&self, frame: Frame);
    fn end(&self);
}

/// Receives desktop sound.
pub trait AudioSink: Send + Sync + 'static {
    /// A new connection begins, which numbers its packets from zero.
    fn start(&self);
    /// One Opus packet of 10 ms. Packets may be missing or out of order.
    fn packet(&self, seq: u32, packet: bytes::Bytes);
}

/// A decoder's way to talk back to the host.
#[derive(Clone)]
pub struct Feedback {
    epoch: u32,
    out: mpsc::UnboundedSender<ControlMessage>,
    stats: Arc<StatsTracker>,
    codec_failed: Arc<Notify>,
}

impl Feedback {
    /// The frame was decoded (`Some(time it took)`) or thrown away (`None`). The host sends new
    /// frames only as old ones are accounted for, so this must be called for every frame.
    pub fn done(&self, header: &VideoFrameHeader, arrival: Arrival, decode: Option<Duration>) {
        let ack = FrameAck {
            session_epoch: header.session_epoch,
            frame_id: header.frame_id,
            decode_us: decode.map_or(0, |d| d.as_micros().min(u32::MAX as u128) as u32),
            client_rx_us: arrival.last_us,
            transfer_us: arrival.last_us.saturating_sub(arrival.first_us) as u32,
            dropped: decode.is_none(),
        };
        if decode.is_some() {
            self.stats.on_decoded(header, &ack, Instant::now());
        }
        let _ = self.out.send(ControlMessage::FrameAck(ack));
    }

    pub fn request_keyframe(&self) {
        let _ = self.out.send(ControlMessage::RequestKeyframe {
            session_epoch: self.epoch,
        });
    }

    /// This device cannot decode the current codec; reconnect asking for another one.
    pub fn codec_unsupported(&self) {
        self.codec_failed.notify_one();
    }
}

/// The established connection, if there is one right now.
struct Live {
    conn: quinn::Connection,
    endpoint: quinn::Endpoint,
    out: mpsc::UnboundedSender<ControlMessage>,
}

/// What a new connection must be told so that it continues where the last one stopped.
struct Desired {
    display: DisplayPreference,
    mirror_output: Option<String>,
    decoders: Vec<Decoder>,
    pair_token: Option<String>,
    paused: bool,
    audio: bool,
}

struct Inner {
    addresses: Vec<String>,
    port: u16,
    host_fingerprint: [u8; 32],
    known: bool,
    identity: Identity,
    device_name: String,
    audio: Option<Arc<dyn AudioSink>>,
    desired: Mutex<Desired>,
    live: Mutex<Option<Live>>,
    seq: AtomicU64,
    stop: watch::Sender<bool>,
    /// The host was asked to close the desktop: a closed connection is not a loss.
    ending: AtomicBool,
    network_changed: Notify,
    resumed: Notify,
    stats: Arc<StatsTracker>,
    sink: Arc<dyn VideoSink>,
    events: Arc<dyn Events>,
    started: Instant,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A session with one PC. Survives connection loss; ends with exactly one [`ClientEvent::Ended`].
pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    pub fn start(
        runtime: &tokio::runtime::Handle,
        config: ClientConfig,
        sink: Arc<dyn VideoSink>,
        events: Arc<dyn Events>,
    ) -> Self {
        let inner = Arc::new(Inner {
            addresses: config.addresses,
            port: config.port,
            host_fingerprint: config.host_fingerprint,
            known: config.known,
            identity: config.identity,
            device_name: config.device_name,
            audio: config.audio,
            desired: Mutex::new(Desired {
                display: config.display,
                mirror_output: config.mirror_output,
                decoders: config.decoders,
                pair_token: config.pair_token,
                paused: false,
                audio: config.audio_on,
            }),
            live: Mutex::new(None),
            seq: AtomicU64::new(0),
            stop: watch::Sender::new(false),
            ending: AtomicBool::new(false),
            network_changed: Notify::new(),
            resumed: Notify::new(),
            stats: Arc::default(),
            sink,
            events,
            started: Instant::now(),
        });
        runtime.spawn(Arc::clone(&inner).supervise());
        Self { inner }
    }

    pub fn next_seq(&self) -> u64 {
        self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Queues a message. Silently ignored while disconnected: replaying old input after a
    /// reconnect would be worse than losing it.
    pub fn send(&self, msg: ControlMessage) {
        if let Some(live) = lock(&self.inner.live).as_ref() {
            let _ = live.out.send(msg);
        }
    }

    pub fn pointer_move(&self, norm_x: u16, norm_y: u16) {
        let seq = self.next_seq();
        if let Some(live) = lock(&self.inner.live).as_ref() {
            let move_ = Datagram::PointerMove {
                seq,
                norm_x,
                norm_y,
            };
            let _ = live.conn.send_datagram(move_.encode());
        }
    }

    /// Gets an image that was copied on the PC. Dropping the future cancels that.
    pub fn image(&self, id: u32) -> impl Future<Output = Result<Vec<u8>>> + Send + use<> {
        let conn = lock(&self.inner.live).as_ref().map(|l| l.conn.clone());
        async move {
            let conn = conn.context("not connected")?;
            clip::fetch(&conn, id).await
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let mut desired = lock(&self.inner.desired);
        if desired.paused != paused {
            desired.paused = paused;
            drop(desired);
            self.send(ControlMessage::SessionPause { paused });
            if !paused {
                self.inner.resumed.notify_one();
            }
        }
    }

    pub fn set_audio(&self, on: bool) {
        lock(&self.inner.desired).audio = on;
        self.send(ControlMessage::SetAudio { on });
    }

    pub fn set_display(&self, display: DisplayPreference, mirror_output: Option<String>) {
        {
            let mut desired = lock(&self.inner.desired);
            if desired.display == display && desired.mirror_output == mirror_output {
                return;
            }
            desired.display = display;
            desired.mirror_output.clone_from(&mirror_output);
        }
        self.send(ControlMessage::Reconfigure {
            display,
            mirror_output,
        });
    }

    /// The phone switched networks: move the connection to the new one instead of waiting for
    /// the old one to time out.
    pub fn network_changed(&self) {
        self.inner.network_changed.notify_one();
    }

    /// Where the PC was reached, which has proven its key there.
    pub fn remote(&self) -> Option<SocketAddr> {
        lock(&self.inner.live)
            .as_ref()
            .map(|l| l.conn.remote_address())
    }

    pub fn stats(&self) -> Stats {
        let rtt = lock(&self.inner.live)
            .as_ref()
            .map_or(Duration::ZERO, |l| l.conn.rtt());
        self.inner.stats.snapshot(rtt, Instant::now())
    }

    /// Ends the session. An isolated desktop on the PC keeps running for a while.
    pub fn stop(&self) {
        self.inner.stop.send_replace(true);
    }

    /// Ends the session and closes the isolated desktop with everything in it.
    pub fn end_desktop(&self) {
        // The host closes the connection once it is done.
        self.inner.ending.store(true, Ordering::SeqCst);
        if lock(&self.inner.live).is_none() {
            return self.stop();
        }
        self.send(ControlMessage::EndDesktop);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Outcome {
    /// Do not try again.
    Final(EndReason, String),
    /// Worth reconnecting.
    Lost(anyhow::Error),
    /// Reconnect immediately with another codec.
    ChangeCodec,
    /// Carry on over this connection, which is already established.
    Switch(Route),
}

struct Route {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    /// Position of the address in the list. Lower is better.
    rank: usize,
}

impl Inner {
    async fn supervise(self: Arc<Self>) {
        let mut stop = self.stop.subscribe();
        let mut lost_since: Option<Instant> = None;
        let mut delay = Duration::ZERO;
        let mut route: Option<Route> = None;
        let (reason, message) = loop {
            let mut streamed = false;
            let again = lost_since.is_some();
            let outcome = tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => Outcome::Final(EndReason::Closed, String::new()),
                outcome = Arc::clone(&self).connect_and_run(route.take(), again, &mut streamed) => outcome,
            };
            let live = lock(&self.live).take();
            if let Some(live) = live {
                live.conn.close(CLOSE_NORMAL.into(), b"client closed");
                // Gives the goodbye a chance to leave before the socket goes away.
                let goodbye = async move {
                    let idle = live.endpoint.wait_idle();
                    let _ = tokio::time::timeout(Duration::from_millis(300), idle).await;
                };
                if matches!(outcome, Outcome::Switch(_)) {
                    tokio::spawn(goodbye);
                } else {
                    goodbye.await;
                }
            }
            self.sink.end();
            let err = match outcome {
                Outcome::Final(reason, message) => break (reason, message),
                _ if self.ending.load(Ordering::SeqCst) => {
                    break (EndReason::Closed, String::new());
                }
                Outcome::ChangeCodec => continue,
                Outcome::Switch(better) => {
                    info!(remote = %better.conn.remote_address(), "Changing the route");
                    route = Some(better);
                    // The PC was reached, so from now on a failure is a loss.
                    lost_since = Some(Instant::now());
                    delay = Duration::ZERO;
                    continue;
                }
                Outcome::Lost(err) => err,
            };
            info!("Connection lost: {err:#}");
            if streamed {
                lost_since = Some(Instant::now());
                delay = Duration::ZERO;
            }
            match lost_since {
                // Never got through at all.
                None => break (EndReason::Unreachable, format!("{err:#}")),
                Some(since) if since.elapsed() > RECONNECT_FOR => {
                    break (
                        EndReason::Unreachable,
                        "The connection to the PC was lost.".into(),
                    );
                }
                Some(_) => self.events.on_event(ClientEvent::Reconnecting),
            }
            // Android takes the network away from an app in the background, so after one try there is
            // no point in more until the app is back.
            let mut waited = false;
            while !delay.is_zero() && lock(&self.desired).paused && !*stop.borrow() {
                waited = true;
                tokio::select! {
                    _ = self.resumed.notified() => {}
                    _ = stop.wait_for(|s| *s) => {}
                }
            }
            if waited {
                lost_since = Some(Instant::now());
                delay = Duration::ZERO;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.resumed.notified() => {}
                _ = self.network_changed.notified() => {}
                _ = stop.wait_for(|s| *s) => {}
            }
            delay = (delay * 2).clamp(Duration::from_millis(300), Duration::from_secs(4));
        };
        self.events.on_event(ClientEvent::Ended { reason, message });
    }

    /// Tries all addresses, giving earlier ones a head start. The first where the PC proves its key
    /// wins. Whatever else answers there says nothing about the other addresses.
    async fn connect(&self, addresses: &[String], timeout: Duration) -> Result<Route, Outcome> {
        let endpoint =
            make_client_endpoint(self.host_fingerprint, &self.identity).map_err(Outcome::Lost)?;
        let mut attempts = JoinSet::new();
        let mut knock = tokio::time::interval(KNOCK_INTERVAL);
        let mut worst: Option<Outcome> = None;
        let mut refused = HashSet::new();
        let hearsay = |i: usize| addresses[i].parse::<SocketAddr>().is_ok();
        // Those at the front share one head start, however many somebody has made up.
        let shared = (0..addresses.len()).take_while(|i| hearsay(*i)).count();
        let head_start =
            |i: usize| ADDRESS_STAGGER * i.saturating_sub(shared.saturating_sub(1)) as u32;
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            if !refused.is_empty()
                && refused.len() == addresses.len()
                && let Some(outcome) = worst
            {
                return Err(outcome);
            }
            let result = tokio::select! {
                _ = knock.tick() => {
                    for (i, address) in addresses.iter().enumerate() {
                        if refused.contains(&i) {
                            continue;
                        }
                        let (endpoint, address, port) =
                            (endpoint.clone(), address.clone(), self.port);
                        let wait = head_start(i);
                        attempts.spawn(async move {
                            tokio::time::sleep(wait).await;
                            let attempt = async {
                                let addr = resolve(&address, port).await?;
                                let attempt = endpoint.connect(addr, "pane")?;
                                Ok(tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await??)
                            };
                            (i, attempt.await)
                        });
                    }
                    continue;
                }
                r = attempts.join_next(), if !attempts.is_empty() => r,
                _ = &mut deadline => None,
            };
            match result {
                Some(Ok((rank, Ok(conn)))) => {
                    return Ok(Route {
                        endpoint,
                        conn,
                        rank,
                    });
                }
                Some(Ok((i, Err(err)))) => {
                    debug!("Address failed: {err:#}");
                    let outcome = classify(err);
                    if matches!(outcome, Outcome::Final(..)) && hearsay(i) {
                        refused.insert(i);
                    } else if matches!(outcome, Outcome::Final(..)) {
                        refused.insert(i);
                        let others = head_start(addresses.len());
                        let soon = tokio::time::Instant::now() + REFUSED_TIMEOUT + others;
                        let soon = soon.min(deadline.deadline());
                        deadline.as_mut().reset(soon);
                        // Explains more than another address timing out.
                        worst = Some(outcome);
                    } else if worst.is_none() {
                        worst = Some(outcome);
                    }
                }
                Some(Err(_)) => {}
                None => {
                    return Err(
                        worst.unwrap_or_else(|| Outcome::Lost(anyhow!("The PC did not answer.")))
                    );
                }
            }
        }
    }

    async fn connect_and_run(
        self: Arc<Self>,
        route: Option<Route>,
        again: bool,
        streamed: &mut bool,
    ) -> Outcome {
        let timeout = if again {
            RECONNECT_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        };
        let route = match route {
            Some(route) => route,
            None => match self.connect(&self.addresses, timeout).await {
                Ok(route) => route,
                // On another network, something else may have an address the PC has at home.
                Err(Outcome::Final(_, message)) if again => return Outcome::Lost(anyhow!(message)),
                Err(outcome) => return outcome,
            },
        };
        info!(remote = %route.conn.remote_address(), "Connected");
        let (out, out_rx) = mpsc::unbounded_channel();
        let outcome = self.run(&route, out, out_rx, streamed).await;
        match outcome {
            Ok(outcome) => outcome,
            // The close code says more than whichever read or write noticed it first.
            Err(err) => match route.conn.close_reason() {
                Some(reason) => classify(reason.into()),
                None => classify(err),
            },
        }
    }

    async fn run(
        &self,
        Route {
            endpoint,
            conn,
            rank,
        }: &Route,
        out: mpsc::UnboundedSender<ControlMessage>,
        mut out_rx: mpsc::UnboundedReceiver<ControlMessage>,
        streamed: &mut bool,
    ) -> Result<Outcome> {
        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
        let hello = {
            let desired = lock(&self.desired);
            ClientHello {
                protocol_version: PROTOCOL_VERSION,
                device_name: self.device_name.clone(),
                decoders: desired.decoders.clone(),
                display: desired.display,
                mirror_output: desired.mirror_output.clone(),
                pair_token: desired.pair_token.clone(),
                audio: desired.audio && self.audio.is_some(),
            }
        };
        let mut codec = hello.decoders.first().map_or(VideoCodec::Hevc, |d| d.codec);
        let asked_audio = hello.audio;
        let asked = (hello.display, hello.mirror_output.clone());
        write_control(&mut ctrl_tx, &ControlMessage::ClientHello(hello)).await?;

        let video = Arc::new(Video {
            order: Mutex::default(),
            assembler: Mutex::default(),
            sink: Arc::clone(&self.sink),
            stats: Arc::clone(&self.stats),
            out: out.clone(),
            codec_failed: Arc::default(),
            started: self.started,
            held: Notify::new(),
        });

        // Aborted when this function returns.
        let mut tasks = JoinSet::new();
        if self.known {
            tasks.spawn(read_streams(conn.clone(), Arc::clone(&video)));
            tasks.spawn(read_datagrams(
                conn.clone(),
                Arc::clone(&video),
                Arc::clone(&self.events),
                self.audio.clone(),
            ));
            tasks.spawn(Arc::clone(&video).watch_gaps());
            let events = Arc::clone(&self.events);
            tasks.spawn(clip::serve(conn.clone(), move |id| events.read_image(id)));
        }
        let (in_tx, mut in_rx) = mpsc::channel(64);
        tasks.spawn(async move {
            loop {
                // Whole messages only: `read_control` must not be cancelled midway.
                let msg = read_control(&mut ctrl_rx).await;
                let failed = msg.is_err();
                if in_tx.send(msg).await.is_err() || failed {
                    return;
                }
            }
        });

        // Fresh for every connection, and given away only once: see `AuthCommit`.
        let mut commitment = None;
        let nonce = pairing_nonce()?;
        let mut check_alive: Option<(Instant, u64)> = None;
        // After a change of network: which address answers best from there?
        let mut search = None;
        let mut search_again = false;
        // Answered as well, in case the connection in use turns out to be dead.
        let mut spare: Option<Route> = None;
        loop {
            let alive_deadline = async {
                match check_alive {
                    Some((at, _)) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                Some(msg) = out_rx.recv() => write_control(&mut ctrl_tx, &msg).await?,
                msg = in_rx.recv() => {
                    let Some(msg) = msg else { return Err(anyhow!("control stream ended")) };
                    match msg? {
                        // Whether it showed a question first proves nothing: it can say what it likes.
                        ControlMessage::ServerHello(_) if !self.known => {
                            return Ok(Outcome::Final(EndReason::Unconfirmed, String::new()));
                        }
                        ControlMessage::ServerHello(hello) => {
                            codec = hello.selected_codec;
                            if !*streamed {
                                *streamed = true;
                                // The link has done its job; it is worthless from now on.
                                let mut desired = lock(&self.desired);
                                desired.pair_token = None;
                                let now = (desired.display, desired.mirror_output.clone());
                                let audio_now = desired.audio && self.audio.is_some();
                                *lock(&self.live) = Some(Live {
                                    conn: conn.clone(),
                                    endpoint: endpoint.clone(),
                                    out: out.clone(),
                                });
                                // As it is now, not as it was at the hello: the user may have
                                // come back since. Sent under the lock, so a later change follows it.
                                if desired.paused {
                                    let _ = out.send(ControlMessage::SessionPause { paused: true });
                                }
                                drop(desired);
                                // Folded or rotated while connecting.
                                if now != asked {
                                    let _ = out.send(ControlMessage::Reconfigure {
                                        display: now.0,
                                        mirror_output: now.1,
                                    });
                                }
                                if audio_now != asked_audio {
                                    let _ = out.send(ControlMessage::SetAudio { on: audio_now });
                                }
                            }
                            self.events.on_event(ClientEvent::Streaming(hello.clone()));
                            video.start(&hello);
                        }
                        ControlMessage::AuthCommit { commitment: c } if commitment.is_none() => {
                            commitment = Some(c);
                            write_control(&mut ctrl_tx, &ControlMessage::AuthNonce { nonce }).await?;
                        }
                        ControlMessage::AuthPending { nonce: theirs } => {
                            if commitment != Some(commit_to(&theirs)) {
                                return Ok(Outcome::Final(
                                    EndReason::HostError,
                                    "The code for this PC could not be checked.".into(),
                                ));
                            }
                            let own = &self.identity.fingerprint_sha256;
                            let code = pairing_code(&self.host_fingerprint, own, &theirs, &nonce);
                            self.events.on_event(ClientEvent::AwaitingApproval { code });
                        }
                        ControlMessage::SessionError { kind, message } => {
                            let reason = match kind {
                                SessionErrorKind::NotAuthorized => EndReason::NotAuthorized,
                                SessionErrorKind::VersionMismatch => EndReason::VersionMismatch,
                                SessionErrorKind::Replaced => EndReason::Replaced,
                                SessionErrorKind::VideoUnavailable => EndReason::HostError,
                            };
                            return Ok(Outcome::Final(reason, message));
                        }
                        other if self.known => self.on_message(other),
                        _ => {}
                    }
                }
                _ = video.codec_failed.notified() => {
                    let mut desired = lock(&self.desired);
                    desired.decoders.retain(|d| d.codec != codec);
                    warn!(?codec, "Decoder refused the codec");
                    if desired.decoders.is_empty() {
                        return Ok(Outcome::Final(
                            EndReason::HostError,
                            "This device could not decode the video.".into(),
                        ));
                    }
                    return Ok(Outcome::ChangeCodec);
                }
                _ = self.network_changed.notified() => {
                    match std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| endpoint.rebind(s)) {
                        Ok(()) => info!("Moving the connection to the new network"),
                        Err(err) => warn!("Could not move to the new network: {err}"),
                    }
                    // Something the PC has to acknowledge, and otherwise ignores.
                    let probe = ControlMessage::RequestKeyframe { session_epoch: 0 };
                    write_control(&mut ctrl_tx, &probe).await?;
                    let received = conn.stats().udp_rx.datagrams;
                    check_alive = Some((Instant::now() + Duration::from_secs(3), received));
                    search = Some(Box::pin(self.connect(&self.addresses, RECONNECT_TIMEOUT)));
                    search_again = true;
                }
                found = async { search.as_mut().expect("checked").await }, if search.is_some() => {
                    search = None;
                    let Ok(found) = found else { continue };
                    if found.rank < *rank {
                        return Ok(Outcome::Switch(found));
                    }
                    // The PC can be reached, so an answer on the old connection is due by now.
                    if let Some((deadline, _)) = &mut check_alive {
                        *deadline = (*deadline).min(Instant::now() + Duration::from_millis(400));
                        spare = Some(found);
                    } else {
                        found.conn.close(CLOSE_NORMAL.into(), b"only looking");
                    }
                    // Wi-Fi that has just come up is slow to answer. Give the better ones longer.
                    if *rank > 0 && std::mem::take(&mut search_again) {
                        let better = &self.addresses[..*rank];
                        search = Some(Box::pin(self.connect(better, BETTER_ROUTE_TIMEOUT)));
                    }
                }
                _ = alive_deadline => {
                    let (_, before) = check_alive.take().expect("deadline was set");
                    let spare = spare.take();
                    if conn.stats().udp_rx.datagrams == before {
                        return Ok(match spare {
                            Some(spare) => Outcome::Switch(spare),
                            None => Outcome::Lost(anyhow!("no answer on the new network")),
                        });
                    }
                    if let Some(spare) = spare {
                        spare.conn.close(CLOSE_NORMAL.into(), b"only looking");
                    }
                }
            }
        }
    }

    fn on_message(&self, msg: ControlMessage) {
        let event = match msg {
            ControlMessage::ClipboardText { text } => ClientEvent::Clipboard(text),
            ControlMessage::ClipboardImage { id, mime } => ClientEvent::ClipboardImage { id, mime },
            ControlMessage::NetworkInfo { relayed, label } => {
                self.stats.set_relayed(relayed);
                ClientEvent::Network { relayed, label }
            }
            ControlMessage::FocusState {
                focus_generation,
                editable,
                purpose,
                caret_rect,
                surrounding_text,
            } => ClientEvent::Focus {
                generation: focus_generation,
                editable,
                purpose,
                caret: caret_rect,
                notice: surrounding_text
                    .filter(|_| !editable && purpose == pane_proto::InputPurpose::Password),
            },
            ControlMessage::CursorShape {
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                is_text_ibeam,
                rgba_zstd,
            } => match decode_cursor_rgba(width, height, &rgba_zstd) {
                Ok(rgba) => ClientEvent::CursorShape {
                    shape_id,
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    is_text_ibeam,
                    rgba,
                },
                Err(err) => return warn!("Bad cursor image: {err:#}"),
            },
            other => return debug!(?other, "Ignoring unexpected message"),
        };
        self.events.on_event(event);
    }
}

async fn resolve(host: &str, port: u16) -> Result<SocketAddr> {
    if let Ok(addr) = host.parse() {
        return Ok(addr);
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    // The socket is IPv4.
    tokio::net::lookup_host((host, port))
        .await?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| anyhow!("{host} has no usable address"))
}

fn classify(err: anyhow::Error) -> Outcome {
    use quinn::ConnectionError as E;
    let Some(reason) = err.downcast_ref::<E>() else {
        return Outcome::Lost(err);
    };
    /// TLS alert `no_application_protocol`: the PC runs a different major version.
    const NO_APPLICATION_PROTOCOL: u8 = 120;
    let no_protocol = quinn::TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL);
    let (reason, message) = match reason {
        E::ApplicationClosed(c) if c.error_code == CLOSE_REPLACED.into() => {
            (EndReason::Replaced, "Another device connected to this PC.")
        }
        E::ApplicationClosed(c) if c.error_code == CLOSE_UNAUTHORIZED.into() => (
            EndReason::NotAuthorized,
            "The PC did not allow this device.",
        ),
        E::ApplicationClosed(c) if c.error_code == CLOSE_VERSION.into() => (
            EndReason::VersionMismatch,
            "The app and the PC run different versions of Pane.",
        ),
        E::ApplicationClosed(c) if c.error_code == CLOSE_SHUTDOWN.into() => {
            return Outcome::Lost(err);
        }
        E::ApplicationClosed(_) => (EndReason::HostError, "The PC ended the session."),
        E::ConnectionClosed(c) if c.error_code == no_protocol => (
            EndReason::VersionMismatch,
            "The app and the PC run different versions of Pane.",
        ),
        E::TransportError(e) if e.to_string().contains("fingerprint mismatch") => (
            EndReason::WrongHost,
            "This is not the PC you paired with. If Pane was reinstalled there, pair again.",
        ),
        E::VersionMismatch => (EndReason::VersionMismatch, "Incompatible versions of Pane."),
        _ => return Outcome::Lost(err),
    };
    Outcome::Final(reason, message.into())
}

/// Incoming video of one connection.
struct Video {
    order: Mutex<FrameOrder>,
    assembler: Mutex<FrameAssembler>,
    sink: Arc<dyn VideoSink>,
    stats: Arc<StatsTracker>,
    out: mpsc::UnboundedSender<ControlMessage>,
    codec_failed: Arc<Notify>,
    started: Instant,
    /// Signalled when frames start waiting for a missing one.
    held: Notify,
}

impl Video {
    fn feedback(&self, epoch: u32) -> Feedback {
        Feedback {
            epoch,
            out: self.out.clone(),
            stats: Arc::clone(&self.stats),
            codec_failed: Arc::clone(&self.codec_failed),
        }
    }

    fn start(&self, hello: &ServerHello) {
        let mut order = lock(&self.order);
        self.sink.configure(
            StreamConfig {
                epoch: hello.session_epoch,
                codec: hello.selected_codec,
                width: hello.coded_width,
                height: hello.coded_height,
            },
            self.feedback(hello.session_epoch),
        );
        let ready = order.start_epoch(hello.session_epoch, Instant::now());
        self.deliver(&order, ready);
    }

    fn receive(&self, frame: ReceivedFrame) {
        let now = Instant::now();
        let us = |t: Instant| t.saturating_duration_since(self.started).as_micros() as u64;
        let arrival = Arrival {
            first_us: us(frame.first),
            last_us: us(now),
        };
        // Held across delivery: two threads must not swap frames after they were put in order.
        let mut order = lock(&self.order);
        let ready = order.push(
            Frame {
                header: frame.header,
                payload: frame.payload,
                arrival,
            },
            now,
        );
        self.deliver(&order, ready);
    }

    fn deliver(&self, order: &FrameOrder, ready: Ready) {
        let feedback = self.feedback(order.epoch());
        for frame in ready.discard {
            feedback.done(&frame.header, frame.arrival, None);
        }
        for frame in ready.decode {
            self.sink.frame(frame);
        }
        if order.is_blocked() {
            self.held.notify_one();
        }
    }

    /// Asks for a keyframe if a missing frame stays missing. Sleeps while nothing is.
    async fn watch_gaps(self: Arc<Self>) {
        loop {
            self.held.notified().await;
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut order = lock(&self.order);
                if order.keyframe_overdue(Instant::now()) {
                    debug!("Missing frame did not arrive; requesting a keyframe");
                    self.feedback(order.epoch()).request_keyframe();
                }
                if !order.is_blocked() {
                    break;
                }
            }
        }
    }
}

async fn read_streams(conn: quinn::Connection, video: Arc<Video>) {
    let mut readers = JoinSet::new();
    loop {
        tokio::select! {
            stream = conn.accept_uni() => {
                let Ok(stream) = stream else { return };
                let video = Arc::clone(&video);
                readers.spawn(async move {
                    let deliver = |frame| video.receive(frame);
                    if let Err(err) = repair::receive_stream(stream, &video.assembler, deliver).await {
                        debug!("Video stream failed: {err:#}");
                    }
                });
            }
            Some(_) = readers.join_next() => {}
        }
    }
}

async fn read_datagrams(
    conn: quinn::Connection,
    video: Arc<Video>,
    events: Arc<dyn Events>,
    audio: Option<Arc<dyn AudioSink>>,
) {
    if let Some(audio) = &audio {
        audio.start();
    }
    while let Ok(raw) = conn.read_datagram().await {
        match Datagram::decode(raw) {
            Ok(Datagram::CursorSync {
                seq,
                norm_x,
                norm_y,
                shape_id,
                visible,
            }) => events.on_event(ClientEvent::CursorMoved {
                seq,
                norm_x,
                norm_y,
                shape_id,
                visible,
            }),
            Ok(Datagram::Repair {
                stream,
                len,
                index,
                count,
                payload,
            }) => {
                let whole = lock(&video.assembler).on_repair(
                    stream,
                    len,
                    index,
                    count,
                    payload,
                    Instant::now(),
                );
                if let Some(frame) = whole {
                    video.receive(frame);
                }
            }
            Ok(Datagram::Audio { seq, payload }) => {
                if let Some(audio) = &audio {
                    audio.packet(seq, payload);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
