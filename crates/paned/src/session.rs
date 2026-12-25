//! One client connection: authorization, then streaming, input and clipboard until it ends.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use pane_control::Showing;
use pane_host_audio::SoundCapture;
use pane_host_input::{
    ClipboardBridge, Copied, CopiedImage, IMAGE_MIMES, InputBackend, InputTarget,
    PointerOutputMapping, TextFields,
};
use pane_host_video::{
    KeptDesktop, LinkQuality, LinkState, StreamGeometry, VideoControlHandle, VideoEvent,
    VideoPipeline, VideoPipelineConfig,
};
use pane_proto::{
    ClientHello, ControlMessage, Datagram, DisplayPreference, Offers, PROTOCOL_VERSION,
    ServerHello, SessionErrorKind, VideoCodec, decode_body, hello_version,
};
use pane_transport::auth::sanitize_name;
use pane_transport::pairing::{commit_to, pairing_code, pairing_nonce};
use pane_transport::{
    CLOSE_NORMAL, CLOSE_UNAUTHORIZED, CLOSE_VERSION, FlowController, FrameSender, FrameTelemetry,
    NetworkPath, clip, detect_tailscale_path, is_tailscale_ip, peer_fingerprint, read_body,
    read_control, write_control,
};
use quinn::SendStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::desktop::Decision;
use crate::host::Host;
use crate::system::KeepAwake;

/// For each message, so that nobody holds a place for long without a word.
const HELLO_TIMEOUT: Duration = Duration::from_secs(4);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Plenty for a hello.
const MAX_STRANGER_MSG_BYTES: usize = 64 * 1024;

/// A panic elsewhere must not stop keys from being released.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub async fn handle_connection(conn: quinn::Connection, host: Arc<Host>) -> Result<()> {
    let Some(client) = peer_fingerprint(&conn) else {
        bail!("client presented no certificate");
    };
    let (ctrl_tx, ctrl_rx, hello) = match admit(&conn, &host, client).await? {
        Some(admitted) => admitted,
        None => return Ok(()),
    };
    // Dropped last, after `run` has released the screen and every key.
    let _ownership = host.take_over(&conn, client).await;
    // It may have been removed since it was let in, before it could be disconnected.
    if !host.clients.is_enrolled(&client) {
        conn.close(CLOSE_UNAUTHORIZED.into(), b"removed");
        return Ok(());
    }
    run(conn, host, client, ctrl_tx, ctrl_rx, hello).await
}

/// Takes the session out of the app however it ends.
struct Shown {
    host: Arc<Host>,
    id: usize,
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.host.hide_session(self.id);
    }
}

/// Everything a connection may do before it is authorized: say who it is and wait for approval.
async fn admit(
    conn: &quinn::Connection,
    host: &Host,
    client: [u8; 32],
) -> Result<Option<(SendStream, quinn::RecvStream, ClientHello)>> {
    // A known phone opens several connections at once while it looks for the best route.
    let _slot = if host.clients.is_enrolled(&client) {
        None
    } else {
        let slot = host.strangers.wait(conn.remote_address().ip());
        Some(slot.context("too many devices waiting for authorization")?)
    };
    let (mut tx, mut rx) = tokio::time::timeout(HELLO_TIMEOUT, conn.accept_bi())
        .await
        .context("no control stream")??;
    let first = hear(&mut rx).await.context("no hello")?;
    // Of a different version, no more than this may be readable.
    let version = hello_version(&first).context("expected a hello, got another message")?;
    if version != PROTOCOL_VERSION {
        let message = format!(
            "This app speaks version {} but the PC speaks version {PROTOCOL_VERSION}. \
             Update whichever is older.",
            version
        );
        refuse(
            conn,
            tx,
            SessionErrorKind::VersionMismatch,
            message,
            CLOSE_VERSION,
        )
        .await;
        return Ok(None);
    }
    let ControlMessage::ClientHello(hello) = decode_body(&first)? else {
        bail!("expected a hello, got another message");
    };
    let name = sanitize_name(&hello.device_name);

    if host.clients.is_enrolled(&client) {
        let _ = host.clients.touch(&client);
        return Ok(Some((tx, rx, hello)));
    }

    let has_token = match hello.pair_token.as_deref().filter(|t| !t.is_empty()) {
        Some(token) => host.clients.redeem_token(token).unwrap_or(false),
        None => false,
    };
    if !has_token {
        let from = conn.remote_address().ip();
        if let Some(pause) = host.strangers.pause(from) {
            info!(device = %name, "Asks too often");
            let message = match pause.as_secs().div_ceil(60) {
                1 => "This device has asked too often. Wait a minute.".into(),
                n => format!("This device has asked too often. Wait {n} minutes."),
            };
            let kind = SessionErrorKind::NotAuthorized;
            refuse(conn, tx, kind, message, CLOSE_UNAUTHORIZED).await;
            return Ok(None);
        }
        let ask = async {
            // Before the code can be known, so that nobody can try many of them.
            let Some(turn) = host.approver.turn().await else {
                return Ok(Decision::Busy);
            };
            // Several of them may have waited for this turn.
            if host.strangers.pause(from).is_some() {
                return Ok(Decision::Busy);
            }
            let question = host.strangers.asking(from);
            let nonce = pairing_nonce()?;
            let commitment = commit_to(&nonce);
            tell(&mut tx, &ControlMessage::AuthCommit { commitment }).await?;
            let ControlMessage::AuthNonce { nonce: theirs } = decode_body(&hear(&mut rx).await?)?
            else {
                bail!("expected a number, got another message");
            };
            let code = pairing_code(&host.fingerprint, &client, &nonce, &theirs);
            info!(device = %name, "Unknown device asks to connect");
            tell(&mut tx, &ControlMessage::AuthPending { nonce }).await?;
            let decision = turn.ask(&name, &code, APPROVAL_TIMEOUT).await;
            if decision == Decision::Allowed {
                question.allowed();
            }
            Ok(decision)
        };
        let decision = tokio::select! {
            decision = ask => decision?,
            err = conn.closed() => bail!("device left before being approved: {err}"),
        };
        let reason = match decision {
            Decision::Allowed => None,
            Decision::Denied => Some("The request was declined on the PC."),
            Decision::TimedOut => Some("Nobody approved this device on the PC in time."),
            Decision::Busy => Some("Another device is waiting for approval. Try again shortly."),
        };
        if let Some(reason) = reason {
            info!(device = %name, ?decision, "Device not admitted");
            let kind = SessionErrorKind::NotAuthorized;
            refuse(conn, tx, kind, reason.into(), CLOSE_UNAUTHORIZED).await;
            return Ok(None);
        }
    }
    host.clients
        .enroll(&client, &name)
        .context("save the new device")?;
    host.changed.send_replace(());
    info!(device = %name, "New device paired");
    Ok(Some((tx, rx, hello)))
}

/// A message from a device that is not authorized yet.
async fn hear(rx: &mut quinn::RecvStream) -> Result<Vec<u8>> {
    tokio::time::timeout(HELLO_TIMEOUT, read_body(rx, MAX_STRANGER_MSG_BYTES))
        .await
        .context("the device went silent")?
}

/// To a device that is not authorized yet. It decides how much it takes, which can be nothing.
async fn tell(tx: &mut SendStream, msg: &ControlMessage) -> Result<()> {
    tokio::time::timeout(HELLO_TIMEOUT, write_control(tx, msg))
        .await
        .context("the device does not listen")?
}

/// Delivers a final error message, then closes.
async fn refuse(
    conn: &quinn::Connection,
    mut tx: SendStream,
    kind: SessionErrorKind,
    message: String,
    code: u32,
) {
    let _ = tell(&mut tx, &ControlMessage::SessionError { kind, message }).await;
    let _ = tx.finish();
    // Closing at once could overtake the message.
    let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
    conn.close(code.into(), b"refused");
}

/// State the session's tasks share.
struct Shared {
    conn: quinn::Connection,
    ctrl: mpsc::Sender<ControlMessage>,
    input: Mutex<Option<InputBackend>>,
    video: Mutex<Option<VideoControlHandle>>,
    flow: Mutex<FlowController>,
    telemetry: Mutex<FrameTelemetry>,
    epoch: AtomicU32,
    /// The client is looking at an isolated desktop: nothing of the main one may reach it.
    isolated: AtomicBool,
    /// The last one copied on that isolated desktop.
    image: Mutex<Option<CopiedImage>>,
}

impl Shared {
    fn with_input(&self, seq: u64, f: impl FnOnce(&mut InputBackend) -> Result<(), String>) {
        if let Some(input) = lock(&self.input).as_mut()
            && let Err(err) = f(input)
        {
            warn!("Input injection failed: {err}");
        }
        if seq > 0
            && let Some(video) = lock(&self.video).as_ref()
        {
            video.set_last_input_seq(seq);
        }
    }

    fn with_video(&self, f: impl FnOnce(&VideoControlHandle)) {
        if let Some(video) = lock(&self.video).as_ref() {
            f(video);
        }
    }

    /// Lets the pipeline know what the network can take now.
    fn publish_link(&self) {
        let link = {
            let flow = lock(&self.flow);
            let budget = flow.budget();
            LinkState {
                max_frames: budget.max_frames,
                max_bytes: budget.max_bytes,
                ack_timeout: budget.ack_timeout,
                quality: LinkQuality {
                    bytes_per_sec: budget.bytes_per_sec,
                    frame_bytes: budget.frame_bytes,
                    sharp_qp: match flow.path() {
                        NetworkPath::LanDirect => 18,
                        _ => 20,
                    },
                },
            }
        };
        self.with_video(|v| v.update_link(link));
    }
}

/// Bridges into one isolated desktop. Kept while that desktop is only being resized.
struct DesktopBridges {
    desktop: String,
    text: TextFields,
    clipboard: Option<ClipboardBridge>,
    _tasks: JoinSet<()>,
}

impl DesktopBridges {
    fn open(desktop: &str, shared: &Arc<Shared>, host: &Arc<Host>) -> Self {
        let mut tasks = JoinSet::new();
        let ctrl = shared.ctrl.clone();
        let text = TextFields::open_separate(desktop, move |msg| {
            let _ = ctrl.try_send(msg);
        });
        let clipboard = ClipboardBridge::start_separate(desktop)
            .inspect_err(|err| warn!("Isolated desktop has no clipboard sharing: {err}"))
            .ok()
            .map(|(bridge, mut copied)| {
                let (shared, host) = (Arc::clone(shared), Arc::clone(host));
                tasks.spawn(async move {
                    while let Some(copied) = copied.recv().await {
                        *lock(&shared.image) = match &copied {
                            Copied::Image(image) => Some(image.clone()),
                            Copied::Text(_) => None,
                        };
                        if !host.settings().share_clipboard {
                            continue;
                        }
                        if shared.ctrl.send(announce_copied(copied)).await.is_err() {
                            return;
                        }
                    }
                });
                bridge
            });
        Self {
            desktop: desktop.to_string(),
            text,
            clipboard,
            _tasks: tasks,
        }
    }
}

fn announce_copied(copied: Copied) -> ControlMessage {
    match copied {
        Copied::Text(text) => ControlMessage::ClipboardText { text },
        Copied::Image(CopiedImage { id, mime, .. }) => ControlMessage::ClipboardImage { id, mime },
    }
}

/// An image the phone asks for, if it is on the desktop the phone is looking at.
fn copied_image(shared: &Shared, host: &Host, id: u32) -> Option<Vec<u8>> {
    if !host.settings().share_clipboard {
        return None;
    }
    let image = if shared.isolated.load(Ordering::Relaxed) {
        lock(&shared.image).clone()
    } else {
        lock(&host.image).clone()
    };
    (image.filter(|i| i.id == id)?.read)()
}

struct Session {
    host: Arc<Host>,
    client: [u8; 32],
    hello: ClientHello,
    shared: Arc<Shared>,
    pipeline: Option<VideoPipeline>,
    pump: JoinSet<()>,
    bridges: Option<DesktopBridges>,
    awake: Option<KeepAwake>,
    capture_ended: mpsc::Sender<()>,
    sound: Sound,
}

/// Desktop sound, which runs while it is wanted and the client is in the foreground.
#[derive(Default)]
struct Sound {
    wanted: bool,
    paused: bool,
    running: Option<JoinSet<()>>,
    /// Kept across pauses: the client drops numbers it has already heard.
    seq: Arc<AtomicU32>,
}

impl Sound {
    async fn update(&mut self, conn: &quinn::Connection) {
        if !self.wanted || self.paused {
            self.running = None;
            return;
        }
        if self.running.is_some() {
            return;
        }
        let started = tokio::task::spawn_blocking(|| SoundCapture::start(None)).await;
        let (capture, mut packets) = match started {
            Ok(Ok(started)) => started,
            Ok(Err(err)) => return warn!("No sound: {err:#}"),
            Err(err) => return warn!("Sound setup panicked: {err}"),
        };
        let (conn, seq) = (conn.clone(), Arc::clone(&self.seq));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let _capture = capture;
            while let Some(payload) = packets.recv().await {
                let seq = seq.fetch_add(1, Ordering::Relaxed);
                let _ = conn.send_datagram(Datagram::Audio { seq, payload }.encode());
            }
        });
        self.running = Some(tasks);
    }
}

async fn run(
    conn: quinn::Connection,
    host: Arc<Host>,
    client: [u8; 32],
    mut ctrl_tx: SendStream,
    mut ctrl_rx: quinn::RecvStream,
    hello: ClientHello,
) -> Result<()> {
    let path = detect_tailscale_path(conn.remote_address().ip()).await;
    info!(device = %sanitize_name(&hello.device_name), path = %path.label(), display = ?hello.display, "Session started");

    let id = conn.stable_id();
    let _shown = Shown {
        host: Arc::clone(&host),
        id,
    };
    let shown = pane_control::Session {
        device: sanitize_name(&hello.device_name),
        fingerprint: pane_proto::format_fingerprint_compact(&client),
        route: route(&path).into(),
        showing: showing(hello.display),
    };
    host.show_session(id, shown);

    let mut flow = FlowController::new(path, Instant::now());
    flow.on_idle_rtt(conn.rtt(), Instant::now());
    let (out_tx, mut out_rx) = mpsc::channel::<ControlMessage>(256);
    let shared = Arc::new(Shared {
        conn: conn.clone(),
        ctrl: out_tx,
        input: Mutex::new(None),
        video: Mutex::new(None),
        flow: Mutex::new(flow),
        telemetry: Mutex::new(FrameTelemetry::new()),
        epoch: AtomicU32::new(0),
        // Known from the start: what is copied before the stream begins may not get through either.
        isolated: AtomicBool::new(is_isolated(hello.display, pane_host_video::offers())),
        image: Mutex::new(None),
    });

    // All of these end with the session, when the set is dropped.
    let mut tasks = JoinSet::new();
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Err(err) = write_control(&mut ctrl_tx, &msg).await {
                debug!("Control stream ended: {err:#}");
                return;
            }
        }
        let _ = ctrl_tx.finish();
        let _ = tokio::time::timeout(Duration::from_secs(1), ctrl_tx.stopped()).await;
    });
    tasks.spawn(read_pointer(Arc::clone(&shared)));
    tasks.spawn(watch_path(Arc::clone(&shared), Arc::clone(&host)));
    tasks.spawn(forward_main_desktop(
        Arc::clone(&shared),
        Arc::clone(&host),
        host.focus.subscribe(),
        host.copied.subscribe(),
    ));
    let images = (Arc::clone(&shared), Arc::clone(&host));
    tasks.spawn(clip::serve(conn.clone(), move |id| {
        copied_image(&images.0, &images.1, id)
    }));
    // `read_control` may not be cancelled halfway through a message, hence its own task.
    let (in_tx, mut in_rx) = mpsc::channel::<ControlMessage>(256);
    tasks.spawn(async move {
        while let Ok(msg) = read_control(&mut ctrl_rx).await {
            if in_tx.send(msg).await.is_err() {
                return;
            }
        }
    });

    let (capture_ended, mut capture_ended_rx) = mpsc::channel(1);
    let (display, mirror_output) = (hello.display, hello.mirror_output.clone());
    let mut session = Session {
        host,
        client,
        hello,
        shared,
        pipeline: None,
        pump: JoinSet::new(),
        bridges: None,
        awake: None,
        capture_ended,
        sound: Sound::default(),
    };
    session.sound.wanted = session.hello.audio && session.host.hardware;
    session.sound.update(&conn).await;

    let mut last_display = (display, mirror_output);
    let mut last_restart: Option<Instant> = None;
    let mut end_desktop = false;
    let mut running = session
        .start_stream(last_display.0, last_display.1.clone())
        .await;
    while running {
        tokio::select! {
            msg = in_rx.recv() => match msg {
                None => break,
                Some(ControlMessage::EndDesktop) => {
                    end_desktop = true;
                    break;
                }
                Some(ControlMessage::Reconfigure { display, mirror_output }) => {
                    last_display = (display, mirror_output);
                    running = session.start_stream(last_display.0, last_display.1.clone()).await;
                }
                Some(msg) => session.handle(msg).await,
            },
            Some(()) = capture_ended_rx.recv() => {
                // Happens when a monitor is unplugged or an isolated desktop logs out.
                let too_soon = last_restart
                    .is_some_and(|at: Instant| at.elapsed() < Duration::from_secs(5));
                if too_soon {
                    session.report("The desktop stopped sending its screen.").await;
                    break;
                }
                last_restart = Some(Instant::now());
                warn!("Screen capture ended; restarting it");
                running = session.start_stream(last_display.0, last_display.1.clone()).await;
            }
        }
    }

    session.stop(end_desktop).await;
    session.log_summary();
    drop(tasks);
    drop(session);
    // Everything that could still queue a message is gone, so the writer drains and finishes.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    conn.close(CLOSE_NORMAL.into(), b"session over");
    Ok(())
}

/// Latest-wins pointer motion.
async fn read_pointer(shared: Arc<Shared>) {
    while let Ok(raw) = shared.conn.read_datagram().await {
        if let Ok(Datagram::PointerMove {
            seq,
            norm_x,
            norm_y,
        }) = Datagram::decode(raw)
        {
            shared.with_input(seq, |input| {
                input
                    .handle_pointer_move(seq, norm_x, norm_y)
                    .map_err(|e| e.to_string())
            });
        }
    }
}

fn route(path: &NetworkPath) -> &'static str {
    match path {
        NetworkPath::LanDirect => "Local network",
        NetworkPath::TailscaleDirect { .. } => "Tailscale, direct",
        NetworkPath::TailscaleDerp { .. } => "Tailscale, relayed",
    }
}

fn showing(display: DisplayPreference) -> Showing {
    match display {
        DisplayPreference::MirrorPhysical => Showing::Monitor,
        DisplayPreference::VirtualMatched { .. } => Showing::ExtraScreen,
        DisplayPreference::IsolatedVirtual { .. } => Showing::SeparateDesktop,
    }
}

/// Notices when Tailscale switches between a relay and a direct route.
async fn watch_path(shared: Arc<Shared>, host: Arc<Host>) {
    let announce = |path: &NetworkPath| ControlMessage::NetworkInfo {
        relayed: path.is_relayed(),
        label: route(path).into(),
    };
    let first = announce(lock(&shared.flow).path());
    let _ = shared.ctrl.send(first).await;
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let ip = shared.conn.remote_address().ip();
        let path = if is_tailscale_ip(ip) {
            detect_tailscale_path(ip).await
        } else {
            NetworkPath::LanDirect
        };
        let changed = {
            let mut flow = lock(&shared.flow);
            let differs = *flow.path() != path;
            if differs {
                flow.on_path_changed(path.clone(), Instant::now());
            }
            differs
        };
        if changed {
            info!(path = %path.label(), "Network path changed");
            shared.publish_link();
            host.update_session(shared.conn.stable_id(), |s| s.route = route(&path).into());
            let _ = shared.ctrl.send(announce(&path)).await;
        }
    }
}

async fn greet(shared: &Shared, host: &Host, hello: ServerHello) {
    let _ = shared.ctrl.send(ControlMessage::ServerHello(hello)).await;
    // A tap into a field that already has the focus should open the keyboard too.
    let focus = host.focus.borrow().clone();
    if let Some(focus) = focus
        && !shared.isolated.load(Ordering::SeqCst)
    {
        let _ = shared.ctrl.send(focus).await;
    }
}

/// Focus and clipboard of the main desktop, unless the client is on an isolated one.
async fn forward_main_desktop(
    shared: Arc<Shared>,
    host: Arc<Host>,
    mut focus: watch::Receiver<Option<ControlMessage>>,
    mut copied: broadcast::Receiver<Copied>,
) {
    use broadcast::error::RecvError;
    let _watching = host.text.watch();
    loop {
        let msg = tokio::select! {
            f = focus.changed() => match (f, focus.borrow_and_update().clone()) {
                (Ok(()), Some(msg)) => Ok(msg),
                (Ok(()), None) => continue,
                (Err(_), _) => return,
            },
            c = copied.recv() => c.map(announce_copied),
        };
        match msg {
            Ok(_) if shared.isolated.load(Ordering::Relaxed) => {}
            Ok(ControlMessage::ClipboardText { .. } | ControlMessage::ClipboardImage { .. })
                if !host.settings().share_clipboard => {}
            Ok(msg) => {
                if shared.ctrl.send(msg).await.is_err() {
                    return;
                }
            }
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

/// Moves encoded frames and cursor updates from the pipeline onto the network.
async fn pump_video(
    shared: Arc<Shared>,
    mut events: mpsc::UnboundedReceiver<VideoEvent>,
    ended: mpsc::Sender<()>,
) {
    let mut sender = FrameSender::new(shared.conn.clone());
    while let Some(event) = events.recv().await {
        match event {
            VideoEvent::EncodedFrame { header, bitstream } => {
                let now = Instant::now();
                let may_repair = {
                    let mut flow = lock(&shared.flow);
                    flow.on_sent(header.frame_id, bitstream.len(), now);
                    flow.path().may_lose_packets()
                };
                match sender.send(&header, bitstream, may_repair).await {
                    Ok(sent) => lock(&shared.telemetry).record_sent(
                        &header,
                        sent.bytes,
                        sent.repair_packets,
                        now,
                    ),
                    Err(err) => {
                        debug!("Video stream ended: {err:#}");
                        return;
                    }
                }
            }
            VideoEvent::CursorShape { .. } => {
                if let Some(msg) = event.into_control_message()
                    && shared.ctrl.send(msg).await.is_err()
                {
                    return;
                }
            }
            VideoEvent::CursorPos { .. } => {
                if let Some(datagram) = event.into_datagram() {
                    let _ = shared.conn.send_datagram(datagram.encode());
                }
            }
            VideoEvent::CaptureEnded => {
                let _ = ended.try_send(());
            }
        }
    }
}

pub(crate) fn is_isolated(display: DisplayPreference, offers: Offers) -> bool {
    let shown = sane_display(display, offers);
    matches!(shown, DisplayPreference::IsolatedVirtual { .. })
}

/// What comes closest to `display` on a PC that has `offers`, in a size the encoder accepts. A
/// client learns what this PC has only once it is connected.
pub(crate) fn sane_display(display: DisplayPreference, offers: Offers) -> DisplayPreference {
    use DisplayPreference::{IsolatedVirtual, MirrorPhysical, VirtualMatched};
    let side = |v: u32| v.clamp(320, 4096);
    let offered = match display {
        IsolatedVirtual {
            width,
            height,
            refresh_mhz,
            scale_percent,
        } if !offers.separate_desktop => VirtualMatched {
            width,
            height,
            refresh_mhz,
            scale_percent,
        },
        other => other,
    };
    match offered {
        VirtualMatched { .. } if !offers.extra_screen => MirrorPhysical,
        DisplayPreference::VirtualMatched {
            width,
            height,
            refresh_mhz,
            scale_percent,
        } => DisplayPreference::VirtualMatched {
            width: side(width),
            height: side(height),
            refresh_mhz: refresh_mhz.clamp(30_000, 240_000),
            scale_percent: scale_percent.clamp(50, 400),
        },
        DisplayPreference::IsolatedVirtual {
            width,
            height,
            refresh_mhz,
            scale_percent,
        } => DisplayPreference::IsolatedVirtual {
            width: side(width),
            height: side(height),
            refresh_mhz: refresh_mhz.clamp(30_000, 240_000),
            scale_percent: scale_percent.clamp(50, 400),
        },
        DisplayPreference::MirrorPhysical => display,
    }
}

impl Session {
    async fn report(&mut self, message: &str) {
        let _ = self
            .shared
            .ctrl
            .send(ControlMessage::SessionError {
                kind: SessionErrorKind::VideoUnavailable,
                message: message.into(),
            })
            .await;
    }

    /// (Re)starts the stream for `display`. False if that failed and the client has been told.
    async fn start_stream(
        &mut self,
        display: DisplayPreference,
        mirror_output: Option<String>,
    ) -> bool {
        let display = sane_display(display, pane_host_video::offers());
        let isolated = matches!(display, DisplayPreference::IsolatedVirtual { .. });
        if isolated {
            self.shared.isolated.store(true, Ordering::SeqCst);
        }
        let running = self.stop_stream().await;

        let epoch = self.host.next_epoch();
        self.shared.epoch.store(epoch, Ordering::SeqCst);
        self.shared.isolated.store(isolated, Ordering::SeqCst);
        lock(&self.shared.flow).clear_in_flight();
        lock(&self.shared.telemetry).clear_pending();

        self.host.update_session(self.shared.conn.stable_id(), |s| {
            s.showing = showing(display)
        });

        if !self.host.hardware {
            let hello = self.hello_without_video(epoch);
            greet(&self.shared, &self.host, hello).await;
            return true;
        }

        let kept = running.or_else(|| self.host.take_desktop(&self.client));
        let kept = if isolated {
            kept
        } else {
            self.bridges = None;
            if let Some(desktop) = kept {
                self.host.keep_desktop(self.client, desktop);
            }
            None
        };

        if self.awake.as_ref().is_none_or(|a| a.monitors == isolated) {
            self.awake = Some(KeepAwake::start(!isolated).await);
        }

        let mut hello = self.hello.clone();
        hello.display = display;
        hello.mirror_output = mirror_output;
        let mut config = VideoPipelineConfig::from_client_hello(&hello, epoch);
        config.calm_desktop = self.host.settings().calm_desktop;

        let started = tokio::task::spawn_blocking(move || {
            let outputs = pane_host_video::monitors();
            VideoPipeline::start(config, kept).map(|(p, rx)| (p, rx, outputs))
        })
        .await;
        let (pipeline, events, outputs) = match started {
            Ok(Ok(started)) => started,
            Ok(Err(err)) => {
                warn!("Could not start the video stream: {err:#}");
                let host = Arc::clone(&self.host);
                let missing = tokio::task::spawn_blocking(move || host.look_for_problems()).await;
                let why = missing.ok().flatten().unwrap_or_else(|| {
                    let err = err.to_string();
                    let err = err.trim_end_matches('.');
                    format!("The PC could not start the video stream: {err}.")
                });
                self.report(&why).await;
                return false;
            }
            Err(err) => {
                warn!("Video startup panicked: {err}");
                self.report("The PC could not start the video stream.")
                    .await;
                return false;
            }
        };

        let geom = pipeline.geometry();
        *lock(&self.shared.video) = Some(pipeline.control());
        self.pipeline = Some(pipeline);
        self.shared.publish_link();

        self.open_input(&geom).await;
        if let Some(desktop) = &geom.separate_desktop {
            // `pane-im` in a desktop that has just started connects by itself within a second.
            if self.bridges.as_ref().is_none_or(|b| b.desktop != *desktop) {
                self.bridges = None;
                self.bridges = Some(DesktopBridges::open(desktop, &self.shared, &self.host));
            }
        }

        info!(
            epoch,
            codec = ?geom.selected_codec,
            size = %format!("{}x{}", geom.coded_width, geom.coded_height),
            isolated,
            resumed = geom.desktop_resumed,
            "Streaming"
        );
        // Before the pump, so that the client learns the epoch before frames carrying it.
        let hello = ServerHello {
            protocol_version: PROTOCOL_VERSION,
            host_name: self.host.name.clone(),
            selected_codec: geom.selected_codec,
            logical_width: geom.logical_width,
            logical_height: geom.logical_height,
            coded_width: geom.coded_width,
            coded_height: geom.coded_height,
            session_epoch: epoch,
            efficiency_profile_active: geom.efficiency_profile_active,
            desktop_resumed: geom.desktop_resumed,
            outputs,
            audio: self.sound.running.is_some(),
            offers: pane_host_video::offers(),
        };
        greet(&self.shared, &self.host, hello).await;
        self.pump.spawn(pump_video(
            Arc::clone(&self.shared),
            events,
            self.capture_ended.clone(),
        ));
        true
    }

    fn hello_without_video(&self, epoch: u32) -> ServerHello {
        ServerHello {
            protocol_version: PROTOCOL_VERSION,
            host_name: self.host.name.clone(),
            selected_codec: self
                .hello
                .decoders
                .first()
                .map_or(VideoCodec::Hevc, |d| d.codec),
            logical_width: 1920,
            logical_height: 1080,
            coded_width: 1920,
            coded_height: 1080,
            session_epoch: epoch,
            efficiency_profile_active: false,
            desktop_resumed: false,
            outputs: Vec::new(),
            audio: false,
            offers: pane_host_video::offers(),
        }
    }

    async fn open_input(&mut self, geom: &StreamGeometry) {
        let target = InputTarget {
            logical_width: geom.logical_width,
            logical_height: geom.logical_height,
            mapping: pointer_mapping_from_geometry(geom),
            separate_desktop: geom.separate_desktop.clone(),
        };
        let opened = tokio::task::spawn_blocking(move || InputBackend::open(&target)).await;
        match opened {
            Ok(Ok(input)) => *lock(&self.shared.input) = Some(input),
            Ok(Err(err)) => warn!("Remote input unavailable: {err}"),
            Err(err) => warn!("Remote input setup panicked: {err}"),
        }
    }

    fn release_input(&self) {
        if let Some(input) = lock(&self.shared.input).as_mut()
            && let Err(err) = input.release_all()
        {
            warn!("Could not release held keys: {err}");
        }
    }

    /// Stops streaming and returns the isolated desktop if one was running.
    async fn stop_stream(&mut self) -> Option<KeptDesktop> {
        self.pump.abort_all();
        *lock(&self.shared.video) = None;
        self.release_input();
        // Must be closed before its compositor may go away.
        *lock(&self.shared.input) = None;
        let pipeline = self.pipeline.take()?;
        tokio::task::spawn_blocking(move || pipeline.stop_keep_desktop())
            .await
            .unwrap_or_default()
    }

    async fn stop(&mut self, end_desktop: bool) {
        let desktop = self.stop_stream().await;
        self.bridges = None;
        self.awake = None;
        let desktop = if end_desktop {
            desktop.or_else(|| self.host.take_desktop(&self.client))
        } else {
            desktop
        };
        let Some(mut desktop) = desktop else { return };
        if end_desktop || !desktop.is_alive() {
            info!("Ending isolated desktop");
            let _ = tokio::task::spawn_blocking(move || drop(desktop)).await;
        } else {
            self.host.keep_desktop(self.client, desktop);
        }
    }

    /// Of the desktop the phone is looking at.
    fn clipboard(&self) -> Option<&ClipboardBridge> {
        match &self.bridges {
            Some(bridges) => bridges.clipboard.as_ref(),
            // Never fall back from an isolated desktop to the main one.
            None if self.shared.isolated.load(Ordering::Relaxed) => None,
            None => self.host.clipboard.as_ref(),
        }
    }

    async fn handle(&mut self, msg: ControlMessage) {
        match msg {
            ControlMessage::FrameAck(ack) => {
                if ack.session_epoch != self.shared.epoch.load(Ordering::SeqCst) {
                    return;
                }
                let (rtt, now) = (self.shared.conn.rtt(), Instant::now());
                lock(&self.shared.telemetry).record_ack(&ack, rtt, now);
                lock(&self.shared.flow).on_ack(&ack, rtt, now);
                self.shared.publish_link();
                self.shared.with_video(|v| v.on_frame_ack(ack.frame_id));
            }
            ControlMessage::PointerButton { seq, .. }
            | ControlMessage::Scroll { seq, .. }
            | ControlMessage::Key { seq, .. } => self.shared.with_input(seq, |input| {
                input
                    .handle_control_message(&msg)
                    .map(drop)
                    .map_err(|e| e.to_string())
            }),
            ControlMessage::ImeCommit { .. }
            | ControlMessage::ImePreedit { .. }
            | ControlMessage::ImeDeleteSurrounding { .. } => self.handle_text(msg).await,
            ControlMessage::ClipboardText { .. } | ControlMessage::ClipboardImage { .. }
                if !self.host.settings().share_clipboard => {}
            ControlMessage::ClipboardText { text } => {
                if let Some(clipboard) = self.clipboard()
                    && let Err(err) = clipboard.set_text(text).await
                {
                    warn!("Could not set the clipboard: {err}");
                }
            }
            ControlMessage::ClipboardImage { id, mime } => {
                if IMAGE_MIMES.contains(&mime.as_str())
                    && let Some(clipboard) = self.clipboard()
                    && let Err(err) =
                        clipboard.set_image(mime, self.host.phone_image(self.client, id))
                {
                    warn!("Could not set the clipboard: {err}");
                }
            }
            ControlMessage::SessionPause { paused } => {
                debug!(paused, "Client visibility changed");
                if paused {
                    self.release_input();
                } else {
                    lock(&self.shared.flow).clear_in_flight();
                    lock(&self.shared.telemetry).clear_pending();
                }
                self.shared.with_video(|v| v.set_paused(paused));
                self.sound.paused = paused;
                self.sound.update(&self.shared.conn).await;
            }
            ControlMessage::SetAudio { on } => {
                self.sound.wanted = on && self.host.hardware;
                self.sound.update(&self.shared.conn).await;
            }
            ControlMessage::RequestKeyframe { session_epoch } => {
                if session_epoch == self.shared.epoch.load(Ordering::SeqCst) {
                    self.shared.with_video(VideoControlHandle::request_keyframe);
                }
            }
            other => debug!(?other, "Ignoring unexpected message"),
        }
    }

    /// Text goes through the input method when it has a focused field, which supports composing.
    /// Otherwise it is typed as keystrokes.
    async fn handle_text(&mut self, msg: ControlMessage) {
        let fields = match &self.bridges {
            Some(bridges) => Some(&bridges.text),
            None if self.shared.isolated.load(Ordering::Relaxed) => None,
            None => Some(&self.host.text),
        };
        let delivered = match fields {
            Some(fields) => fields.deliver(&msg).await,
            None => false,
        };
        let (seq, typed): (u64, Option<ControlMessage>) = match &msg {
            ControlMessage::ImeCommit { seq, .. }
            | ControlMessage::ImePreedit { seq, .. }
            | ControlMessage::ImeDeleteSurrounding { seq, .. } => {
                (*seq, (!delivered).then_some(msg))
            }
            _ => return,
        };
        self.shared.with_input(seq, |input| {
            match typed {
                Some(ControlMessage::ImeCommit {
                    text,
                    focus_generation,
                    ..
                }) => input.type_text(&text, focus_generation),
                Some(ControlMessage::ImeDeleteSurrounding {
                    before_chars,
                    after_chars,
                    focus_generation,
                    ..
                }) => input.delete_surrounding(before_chars, after_chars, focus_generation),
                // Keystrokes cannot show unfinished text; it is typed once committed.
                _ => Ok(()),
            }
            .map_err(|e| e.to_string())
        });
    }

    fn log_summary(&self) {
        let (budget, path) = {
            let flow = lock(&self.shared.flow);
            (flow.budget(), flow.path().clone())
        };
        let s = lock(&self.shared.telemetry).snapshot(
            Instant::now(),
            self.shared.conn.rtt(),
            0,
            &budget,
            &path,
        );
        info!(
            path = %s.path_label,
            frames = s.frames_sent,
            acked = s.frames_acked,
            mb = s.bytes_sent / 1_000_000,
            rtt_us = s.quic_rtt_us,
            encode_us = s.ewma_encode_us,
            decode_us = s.ewma_decode_us,
            capture_to_decoded_us = s.ewma_e2e_us,
            kbps = s.target_kbps,
            "Session ended"
        );
    }
}

pub(crate) fn pointer_mapping_from_geometry(geom: &StreamGeometry) -> Option<PointerOutputMapping> {
    if geom.output_w == 0 || geom.output_h == 0 || geom.desktop_w == 0 || geom.desktop_h == 0 {
        return None;
    }
    Some(PointerOutputMapping {
        output_x: geom.output_x,
        output_y: geom.output_y,
        output_w: geom.output_w,
        output_h: geom.output_h,
        desktop_min_x: geom.desktop_min_x,
        desktop_min_y: geom.desktop_min_y,
        desktop_w: geom.desktop_w,
        desktop_h: geom.desktop_h,
    })
}
