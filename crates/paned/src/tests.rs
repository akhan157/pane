use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

#[cfg(unix)]
use pane_host_input::{Copied, CopiedImage};
use pane_proto::{
    ClientHello, ControlMessage, DisplayPreference, FrameAck, Offers, PROTOCOL_VERSION,
    ServerHello, SessionErrorKind, VideoCodec,
};
use pane_transport::auth::ClientStore;
#[cfg(unix)]
use pane_transport::clip;
use pane_transport::pairing::{commit_to, pairing_code};
use pane_transport::{
    CLOSE_REPLACED, CLOSE_UNAUTHORIZED, Identity, make_client_endpoint, make_server_endpoint,
    read_control, write_control,
};
use quinn::{Connection, RecvStream, SendStream};

use crate::control;
use crate::desktop::Decision;
use crate::files::Taildrop;
use crate::host::Host;
use crate::pairing::Pairing;
use crate::session;

#[test]
fn a_mode_the_pc_lacks_becomes_the_closest_it_has() {
    use DisplayPreference::{IsolatedVirtual, MirrorPhysical, VirtualMatched};
    let separate = IsolatedVirtual {
        width: 1968,
        height: 2184,
        refresh_mhz: 120_000,
        scale_percent: 175,
    };
    let extra = VirtualMatched {
        width: 1968,
        height: 2184,
        refresh_mhz: 120_000,
        scale_percent: 175,
    };
    let has = |extra_screen, separate_desktop| Offers {
        extra_screen,
        separate_desktop,
    };
    let shown = |display, offers| session::sane_display(display, offers);
    assert_eq!(shown(separate, has(true, true)), separate);
    assert_eq!(shown(separate, has(true, false)), extra);
    assert_eq!(shown(separate, has(false, false)), MirrorPhysical);
    assert!(session::is_isolated(separate, has(true, true)));
    assert!(!session::is_isolated(separate, has(true, false)));
    assert_eq!(shown(extra, has(true, false)), extra);
    assert_eq!(shown(extra, has(false, true)), MirrorPhysical);
    assert_eq!(shown(MirrorPhysical, has(true, true)), MirrorPhysical);
}

struct TestHost {
    addr: std::net::SocketAddr,
    fingerprint: [u8; 32],
    clients: ClientStore,
    dir: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    host: Arc<Host>,
    control: tokio::task::JoinHandle<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.task.abort();
        self.control.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl TestHost {
    fn start(decision: Decision) -> Self {
        Self::start_asking(Some(decision))
    }

    /// Without a decision, the app has to answer.
    fn start_asking(decision: Option<Decision>) -> Self {
        Self::start_with(decision, |_| None)
    }

    fn start_with(
        decision: Option<Decision>,
        taildrop: impl FnOnce(&std::path::Path) -> Option<Taildrop>,
    ) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("paned-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config");
        let identity =
            Identity::load_or_generate(&config.join("identity.der"), "test-host").unwrap();
        let endpoint = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let clients = ClientStore::new(&config);
        let host = Host::start(
            Pairing {
                name: "test-host".into(),
                identity: Identity::load_or_generate(&config.join("identity.der"), "x").unwrap(),
                clients: clients.clone(),
                port: addr.port(),
            },
            &config,
            false,
            Some(dir.join("im.sock")),
            taildrop(&dir),
        );
        if let Some(decision) = decision {
            host.approver.fixed.set(decision).unwrap();
        }
        let control = tokio::spawn(control::serve(dir.join("app.sock"), Arc::clone(&host)));
        let shared = Arc::clone(&host);
        let task = tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    if let Some(conn) = host.strangers.shake_hands(incoming).await {
                        let _ = session::handle_connection(conn, host).await;
                    }
                });
            }
        });
        Self {
            addr,
            fingerprint: identity.fingerprint_sha256,
            clients,
            dir,
            host: shared,
            control,
            task,
        }
    }
}

fn hello(token: Option<String>) -> ClientHello {
    ClientHello {
        protocol_version: PROTOCOL_VERSION,
        device_name: "Test phone".into(),
        decoders: vec![VideoCodec::Hevc.into(), VideoCodec::H264.into()],
        display: DisplayPreference::MirrorPhysical,
        mirror_output: None,
        pair_token: token,
        audio: false,
    }
}

struct Phone {
    conn: Connection,
    tx: SendStream,
    rx: RecvStream,
    /// Of the host and of this phone.
    keys: [[u8; 32]; 2],
}

impl Phone {
    async fn connect(host: &TestHost, id: &Identity, token: Option<String>) -> Self {
        let endpoint = make_client_endpoint(host.fingerprint, id).unwrap();
        let conn = endpoint.connect(host.addr, "pane").unwrap().await.unwrap();
        let (mut tx, rx) = conn.open_bi().await.unwrap();
        write_control(&mut tx, &ControlMessage::ClientHello(hello(token)))
            .await
            .unwrap();
        let keys = [host.fingerprint, id.fingerprint_sha256];
        Self { conn, tx, rx, keys }
    }

    /// Next message, skipping the network status that may arrive at any time.
    async fn next(&mut self) -> ControlMessage {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), read_control(&mut self.rx))
                .await
                .expect("timed out waiting for the host")
                .unwrap();
            if !matches!(msg, ControlMessage::NetworkInfo { .. }) {
                return msg;
            }
        }
    }

    /// The code this phone shows while its owner is being asked.
    async fn code(&mut self) -> String {
        let ControlMessage::AuthCommit { commitment } = self.next().await else {
            panic!("expected to wait for approval");
        };
        let nonce = [5; 32];
        write_control(&mut self.tx, &ControlMessage::AuthNonce { nonce })
            .await
            .unwrap();
        let ControlMessage::AuthPending { nonce: theirs } = self.next().await else {
            panic!("expected the other number");
        };
        assert_eq!(commit_to(&theirs), commitment);
        pairing_code(&self.keys[0], &self.keys[1], &theirs, &nonce)
    }

    async fn hello(&mut self) -> ServerHello {
        match self.next().await {
            ControlMessage::ServerHello(h) => h,
            other => panic!("expected ServerHello, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn unknown_device_gets_nothing_until_approved() {
    let host = TestHost::start(Decision::Denied);
    let id = Identity::generate("phone").unwrap();
    let mut phone = Phone::connect(&host, &id, Some("not-a-token".into())).await;
    phone.code().await;
    match phone.next().await {
        ControlMessage::SessionError { kind, .. } => {
            assert_eq!(kind, SessionErrorKind::NotAuthorized)
        }
        other => panic!("expected refusal, got {other:?}"),
    }
    match phone.conn.closed().await {
        quinn::ConnectionError::ApplicationClosed(c) => {
            assert_eq!(c.error_code, CLOSE_UNAUTHORIZED.into())
        }
        other => panic!("{other:?}"),
    }
    assert!(!host.clients.is_enrolled(&id.fingerprint_sha256));
}

#[tokio::test]
async fn approval_and_token_both_pair_permanently() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("phone").unwrap();
    let mut phone = Phone::connect(&host, &id, None).await;
    phone.code().await;
    phone.hello().await;
    phone.conn.close(0u32.into(), b"");
    Phone::connect(&host, &id, None).await.hello().await;

    let host = TestHost::start(Decision::Denied);
    let token = host.clients.create_token(60).unwrap();
    Phone::connect(&host, &id, Some(token.clone()))
        .await
        .hello()
        .await;
    Phone::connect(&host, &id, None).await.hello().await;
    // The same link does not work for a second device.
    let thief = Identity::generate("thief").unwrap();
    let mut thief = Phone::connect(&host, &thief, Some(token)).await;
    thief.code().await;
}

/// Someone in between learns the PC's half of the code only after they have settled on their own.
#[tokio::test]
async fn code_differs_every_time_and_takes_a_while() {
    let host = TestHost::start(Decision::Denied);
    let id = Identity::generate("phone").unwrap();
    let start = std::time::Instant::now();
    let mut codes = std::collections::HashSet::new();
    for _ in 0..4 {
        // Leaving early does not make it any faster.
        let mut phone = Phone::connect(&host, &id, None).await;
        codes.insert(phone.code().await);
        phone.conn.close(0u32.into(), b"");
    }
    assert!(codes.len() > 2, "{codes:?}");
    assert!(start.elapsed() > Duration::from_millis(850));
}

#[tokio::test]
async fn a_future_version_is_told_so() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("phone").unwrap();
    let endpoint = make_client_endpoint(host.fingerprint, &id).unwrap();
    let conn = endpoint.connect(host.addr, "pane").unwrap().await.unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    // Version 99 and then nothing this one can read.
    tx.write_all(&[0, 0, 0, 5, 0, 99, 255, 255, 255])
        .await
        .unwrap();
    let ControlMessage::SessionError { kind, message } = read_control(&mut rx).await.unwrap()
    else {
        panic!("expected an explanation");
    };
    assert_eq!(kind, SessionErrorKind::VersionMismatch);
    assert!(message.contains("99"), "{message}");
}

#[tokio::test]
async fn strangers_cannot_send_much() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("phone").unwrap();
    let endpoint = make_client_endpoint(host.fingerprint, &id).unwrap();
    let conn = endpoint.connect(host.addr, "pane").unwrap().await.unwrap();
    let (mut tx, _rx) = conn.open_bi().await.unwrap();
    tx.write_all(&(1024 * 1024u32).to_be_bytes()).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    closed.expect("the PC waits for all of it");
}

#[tokio::test]
async fn silent_strangers_do_not_keep_places_for_long() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("silent").unwrap();
    let endpoint = make_client_endpoint(host.fingerprint, &id).unwrap();
    let mut silent = Vec::new();
    for _ in 0..12 {
        silent.push(endpoint.connect(host.addr, "pane").unwrap().await.unwrap());
    }
    // From the same address, so this one has to wait as well, but only for them to be cut off.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let token = host.clients.create_token(60).unwrap();
    let phone = Identity::generate("phone").unwrap();
    Phone::connect(&host, &phone, Some(token))
        .await
        .hello()
        .await;
}

/// One that takes no data, so that nothing can be sent to it.
#[tokio::test]
async fn a_deaf_stranger_does_not_keep_others_from_pairing() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("deaf").unwrap();
    let mut transport = quinn::TransportConfig::default();
    transport.stream_receive_window(0u32.into());
    transport.keep_alive_interval(Some(Duration::from_secs(1)));
    let mut config = pane_transport::make_client_config(host.fingerprint, &id).unwrap();
    config.transport_config(Arc::new(transport));
    let endpoint = make_client_endpoint(host.fingerprint, &id).unwrap();
    let conn = endpoint.connect_with(config, host.addr, "pane").unwrap();
    let conn = conn.await.unwrap();
    let (mut tx, _rx) = conn.open_bi().await.unwrap();
    write_control(&mut tx, &ControlMessage::ClientHello(hello(None)))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(12), conn.closed()).await;
    closed.expect("the PC waits for it for ever");

    let phone = Identity::generate("phone").unwrap();
    let mut phone = Phone::connect(&host, &phone, None).await;
    phone.code().await;
    phone.hello().await;
}

#[tokio::test]
async fn whoever_is_refused_again_and_again_has_to_wait() {
    let host = TestHost::start(Decision::Denied);
    let id = Identity::generate("phone").unwrap();
    for _ in 0..4 {
        let mut phone = Phone::connect(&host, &id, None).await;
        phone.code().await;
        assert!(matches!(
            phone.next().await,
            ControlMessage::SessionError { .. }
        ));
    }
    let mut phone = Phone::connect(&host, &id, None).await;
    match phone.next().await {
        ControlMessage::SessionError { kind, message } => {
            assert_eq!(kind, SessionErrorKind::NotAuthorized);
            assert!(message.contains("too often"), "{message}");
        }
        other => panic!("asked again: {other:?}"),
    }
    // A link still works.
    let token = host.clients.create_token(60).unwrap();
    Phone::connect(&host, &id, Some(token)).await.hello().await;
}

#[tokio::test]
async fn newest_device_takes_over() {
    let host = TestHost::start(Decision::Allowed);
    let (a, b) = (
        Identity::generate("a").unwrap(),
        Identity::generate("b").unwrap(),
    );
    let mut first = Phone::connect(&host, &a, None).await;
    first.code().await;
    first.hello().await;
    let mut second = Phone::connect(&host, &b, None).await;
    second.code().await;
    second.hello().await;
    match first.conn.closed().await {
        quinn::ConnectionError::ApplicationClosed(c) => {
            assert_eq!(c.error_code, CLOSE_REPLACED.into())
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn reconfigure_bumps_epoch_and_stale_messages_are_harmless() {
    let host = TestHost::start(Decision::Allowed);
    let id = Identity::generate("phone").unwrap();
    let mut phone = Phone::connect(&host, &id, None).await;
    phone.code().await;
    let first = phone.hello().await;
    let reconfigure = ControlMessage::Reconfigure {
        display: DisplayPreference::MirrorPhysical,
        mirror_output: Some("DP-1".into()),
    };
    write_control(&mut phone.tx, &reconfigure).await.unwrap();
    assert!(phone.hello().await.session_epoch > first.session_epoch);

    // Acknowledgements for an old stream and unexpected messages are harmless.
    let ack = FrameAck {
        session_epoch: first.session_epoch,
        frame_id: 1,
        decode_us: 1500,
        client_rx_us: 2000,
        transfer_us: 0,
        dropped: false,
    };
    write_control(&mut phone.tx, &ControlMessage::FrameAck(ack))
        .await
        .unwrap();
    write_control(
        &mut phone.tx,
        &ControlMessage::SessionPause { paused: true },
    )
    .await
    .unwrap();
    write_control(&mut phone.tx, &ControlMessage::EndDesktop)
        .await
        .unwrap();
    assert!(matches!(
        phone.conn.closed().await,
        quinn::ConnectionError::ApplicationClosed(c) if c.error_code == 0u32.into()
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn text_reaches_input_method() {
    use pane_host_input::linux::im_bridge::{HostToIm, ImBridgeClient, ImToHost};
    use pane_proto::InputPurpose;

    let host = TestHost::start(Decision::Allowed);
    let mut im = ImBridgeClient::connect(&host.dir.join("im.sock"))
        .await
        .unwrap();
    im.send(&ImToHost::Hello {
        kwin_im_active: true,
        pid: 1,
    })
    .await
    .unwrap();

    let id = Identity::generate("phone").unwrap();
    let mut phone = Phone::connect(&host, &id, None).await;
    phone.code().await;
    phone.hello().await;

    let focus = ImToHost::FocusState {
        focus_generation: 5,
        editable: true,
        purpose: InputPurpose::Url,
        caret_rect: None,
        surrounding_text: None,
    };
    im.send(&focus).await.unwrap();
    assert_eq!(
        Some(phone.next().await),
        focus.clone().into_control_message()
    );

    let commit = ControlMessage::ImeCommit {
        seq: 12,
        focus_generation: 5,
        text: "example.com".into(),
    };
    write_control(&mut phone.tx, &commit).await.unwrap();
    assert_eq!(
        im.recv().await.unwrap(),
        HostToIm::from_control_message(&commit)
    );

    // Whoever connects now is told what has the focus.
    let mut phone = Phone::connect(&host, &id, None).await;
    phone.hello().await;
    assert_eq!(Some(phone.next().await), focus.into_control_message());
}

#[test]
fn pointer_mapping_from_geometry_matches_multi_monitor_rect() {
    let geom = pane_host_video::StreamGeometry {
        logical_width: 1312,
        logical_height: 1456,
        coded_width: 1968,
        coded_height: 2184,
        selected_codec: VideoCodec::Hevc,
        efficiency_profile_active: true,
        backend_name: "vaapi",
        output_x: 3000,
        output_y: 380,
        output_w: 1312,
        output_h: 1456,
        desktop_min_x: 1080,
        desktop_min_y: 380,
        desktop_w: 3232,
        desktop_h: 1456,
        separate_desktop: None,
        desktop_resumed: false,
    };
    let mapping = session::pointer_mapping_from_geometry(&geom).unwrap();
    let (dx, dy) = mapping.map_norm(32768, 32768);
    let (gx, gy) = geom.map_normalized_to_desktop(32768, 32768);
    assert!(dx.abs_diff(gx) <= 2 && dy.abs_diff(gy) <= 2);
    assert!(dx > 45_000, "right-hand monitor expected, got {dx}");
}

#[cfg(unix)]
mod app {
    use pane_client::{
        Client, ClientConfig, ClientEvent, Events, Feedback, Frame, StreamConfig, VideoSink,
    };
    use pane_control::{Event, Receiver, Request, Sender, Settings, State};

    use super::*;

    struct App(Receiver, Sender);

    impl App {
        async fn open(host: &TestHost) -> Self {
            let path = host.dir.join("app.sock");
            for _ in 0..200 {
                if let Ok(stream) = pane_control::connect(&path).await {
                    let (rx, tx) = pane_control::split(stream);
                    return Self(rx, tx);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no control socket");
        }

        async fn send(&mut self, request: Request) {
            self.1.send(&request).await.unwrap();
        }

        async fn event(&mut self) -> Event {
            tokio::time::timeout(Duration::from_secs(5), self.0.next())
                .await
                .expect("timed out waiting for the daemon")
                .unwrap()
                .unwrap()
        }

        async fn state(&mut self, wanted: impl Fn(&State) -> bool) -> State {
            loop {
                if let Event::State(state) = self.event().await
                    && wanted(&state)
                {
                    return *state;
                }
            }
        }
    }

    async fn closed_with(phone: &Phone) -> u64 {
        match phone.conn.closed().await {
            quinn::ConnectionError::ApplicationClosed(c) => c.error_code.into_inner(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn app_allows_shows_and_removes_a_device() {
        let host = TestHost::start_asking(None);
        let mut app = App::open(&host).await;
        let first = app.state(|_| true).await;
        assert_eq!(first.version, env!("CARGO_PKG_VERSION"));
        assert!(first.devices.is_empty() && first.session.is_none() && first.asking.is_none());

        let id = Identity::generate("phone").unwrap();
        let mut phone = Phone::connect(&host, &id, None).await;
        let code = phone.code().await;
        let asking = app.state(|s| s.asking.is_some()).await.asking.unwrap();
        assert_eq!((&*asking.device, &asking.code), ("Test phone", &code));

        // An answer to another question changes nothing.
        let wrong = "000".to_string();
        app.send(Request::Answer {
            code: wrong,
            allow: false,
        })
        .await;
        app.send(Request::Answer { code, allow: true }).await;
        phone.hello().await;
        let state = app.state(|s| s.session.is_some()).await;
        assert!(state.asking.is_none());
        let session = state.session.unwrap();
        assert_eq!(session.showing, pane_control::Showing::Monitor);
        assert_eq!(state.devices[0].fingerprint, session.fingerprint);

        let fingerprint = session.fingerprint;
        app.send(Request::Remove { fingerprint }).await;
        assert_eq!(closed_with(&phone).await, u64::from(CLOSE_UNAUTHORIZED));
        app.state(|s| s.devices.is_empty() && s.session.is_none())
            .await;
        assert!(!host.clients.is_enrolled(&id.fingerprint_sha256));
    }

    struct Screen;

    impl VideoSink for Screen {
        fn configure(&self, _: StreamConfig, _: Feedback) {}
        fn frame(&self, _: Frame) {}
        fn end(&self) {}
    }

    struct Shown(tokio::sync::mpsc::UnboundedSender<ClientEvent>);

    impl Events for Shown {
        fn on_event(&self, event: ClientEvent) {
            let _ = self.0.send(event);
        }
    }

    #[tokio::test]
    async fn phone_and_pc_show_the_same_code() {
        let host = TestHost::start_asking(None);
        let mut app = App::open(&host).await;
        let config = ClientConfig {
            addresses: vec![host.addr.ip().to_string()],
            port: host.addr.port(),
            host_fingerprint: host.fingerprint,
            identity: Identity::generate("phone").unwrap(),
            device_name: "Real client".into(),
            decoders: vec![VideoCodec::H264.into()],
            display: DisplayPreference::MirrorPhysical,
            mirror_output: None,
            pair_token: None,
            known: true,
            audio: None,
            audio_on: false,
        };
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let runtime = tokio::runtime::Handle::current();
        let _client = Client::start(&runtime, config, Arc::new(Screen), Arc::new(Shown(tx)));
        let asking = app.state(|s| s.asking.is_some()).await.asking.unwrap();
        let mut event = async || {
            let next = tokio::time::timeout(Duration::from_secs(5), events.recv());
            next.await.expect("no event").expect("client gone")
        };
        let ClientEvent::AwaitingApproval { code } = event().await else {
            panic!("expected a code");
        };
        assert_eq!(asking.code, code);
        app.send(Request::Answer { code, allow: true }).await;
        assert!(matches!(event().await, ClientEvent::Streaming(_)));
    }

    #[tokio::test]
    async fn app_declines_and_a_device_that_leaves_is_forgotten() {
        let host = TestHost::start_asking(None);
        let mut app = App::open(&host).await;
        let id = Identity::generate("phone").unwrap();
        let mut phone = Phone::connect(&host, &id, None).await;
        phone.code().await;
        let code = app.state(|s| s.asking.is_some()).await.asking.unwrap().code;
        app.send(Request::Answer { code, allow: false }).await;
        assert_eq!(closed_with(&phone).await, u64::from(CLOSE_UNAUTHORIZED));
        app.state(|s| s.asking.is_none()).await;

        let mut phone = Phone::connect(&host, &id, None).await;
        phone.code().await;
        app.state(|s| s.asking.is_some()).await;
        phone.conn.close(0u32.into(), b"");
        app.state(|s| s.asking.is_none()).await;
    }

    #[tokio::test]
    async fn link_from_the_app_pairs_once_and_disconnect_keeps_the_device() {
        let host = TestHost::start(Decision::Denied);
        let mut app = App::open(&host).await;
        app.send(Request::Pair { hours: 1 }).await;
        let uri = loop {
            if let Event::PairLink { uri, .. } = app.event().await {
                break uri;
            }
        };
        let link = pane_proto::PairingUri::parse(&uri).unwrap();
        assert_eq!(link.port, host.addr.port());
        let id = Identity::generate("phone").unwrap();
        let mut phone = Phone::connect(&host, &id, link.token.clone()).await;
        phone.hello().await;
        app.state(|s| s.session.is_some() && s.devices.len() == 1)
            .await;
        let thief = Identity::generate("thief").unwrap();
        let mut thief = Phone::connect(&host, &thief, link.token).await;
        thief.code().await;

        app.send(Request::Disconnect).await;
        assert_eq!(closed_with(&phone).await, 0);
        let state = app.state(|s| s.session.is_none()).await;
        assert_eq!(state.devices.len(), 1);
        Phone::connect(&host, &id, None).await.hello().await;
    }

    #[tokio::test]
    async fn clipboard_stays_here_once_switched_off() {
        let host = TestHost::start(Decision::Allowed);
        let mut app = App::open(&host).await;
        let id = Identity::generate("phone").unwrap();
        let mut phone = Phone::connect(&host, &id, None).await;
        phone.code().await;
        phone.hello().await;
        let copied = |text: &str| {
            let text = Copied::Text(text.into());
            drop(host.host.copied.send(text));
        };
        copied("shared");
        let text = "shared".into();
        assert_eq!(phone.next().await, ControlMessage::ClipboardText { text });

        let off = Settings {
            share_clipboard: false,
            calm_desktop: false,
            receive_files: false,
        };
        app.send(Request::Set(off)).await;
        app.state(|s| s.settings == off).await;
        copied("secret");
        let on = Settings {
            share_clipboard: true,
            ..off
        };
        // Give the message above time to be dropped, or to get out.
        tokio::time::sleep(Duration::from_millis(100)).await;
        app.send(Request::Set(on)).await;
        app.state(|s| s.settings == on).await;
        copied("shared again");
        let text = "shared again".into();
        assert_eq!(phone.next().await, ControlMessage::ClipboardText { text });

        let saved = std::fs::read(host.dir.join("config/settings.json")).unwrap();
        assert_eq!(serde_json::from_slice::<Settings>(&saved).unwrap(), on);
    }

    /// Stands in for `tailscale`. `inbox` holds what others have sent, `out` what was sent away.
    #[cfg(unix)]
    const TAILSCALE: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1 $2" in
"status --json") cat status ;;
"file get")
    for to; do :; done
    [ -e denied ] && { echo "Access denied: use --operator" >&2; exit 1; }
    while [ -z "$(ls inbox)" ]; do sleep 0.02; done
    for f in inbox/*; do
        name=${f#inbox/}
        case "$name" in part*) printf half >"$to/$name"; rm "$f"; echo "connection lost" >&2; exit 1 ;; esac
        cp "$f" "$to/$name"
        echo "wrote $name as $to/$name ($(($(wc -c <"$f"))) bytes)"
        rm "$f"
    done ;;
"file cp")
    [ "$4" = 100.64.0.9: ] || { echo "unknown target" >&2; exit 1; }
    case "$3" in *slow*) echo '# warning: phone is not replying; trying anyway' >&2; exec sleep 60 ;; esac
    cp "$3" out/ ;;
esac
"#;

    #[tokio::test]
    async fn images_are_fetched_from_the_right_side_only_while_shared() {
        let host = TestHost::start(Decision::Allowed);
        let id = Identity::generate("phone").unwrap();
        let mut phone = Phone::connect(&host, &id, None).await;
        phone.code().await;
        phone.hello().await;
        let copy = |id: u32| {
            let image = CopiedImage {
                id,
                mime: "image/png".into(),
                read: Arc::new(move || Some(vec![id as u8; 100_000])),
            };
            *host.host.image.lock().unwrap() = Some(image.clone());
            drop(host.host.copied.send(Copied::Image(image)));
        };
        copy(5);
        let mime = "image/png".to_string();
        assert_eq!(
            phone.next().await,
            ControlMessage::ClipboardImage { id: 5, mime }
        );
        let conn = phone.conn.clone();
        assert_eq!(clip::fetch(&conn, 5).await.unwrap(), vec![5; 100_000]);
        copy(6);
        assert!(
            clip::fetch(&conn, 5).await.is_err(),
            "a newer one replaced it"
        );

        // The other way round.
        tokio::spawn(clip::serve(conn.clone(), |id| {
            (id == 9).then(|| vec![9; 1000])
        }));
        let from_phone = |number| {
            let read = host.host.phone_image(id.fingerprint_sha256, number);
            tokio::task::spawn_blocking(move || read())
        };
        assert_eq!(from_phone(9).await.unwrap(), Some(vec![9; 1000]));
        assert_eq!(from_phone(8).await.unwrap(), None);
        let stranger = host.host.phone_image([0; 32], 9);
        assert_eq!(
            tokio::task::spawn_blocking(move || stranger())
                .await
                .unwrap(),
            None
        );

        let mut app = App::open(&host).await;
        let off = Settings {
            share_clipboard: false,
            ..Settings::default()
        };
        app.send(Request::Set(off)).await;
        app.state(|s| s.settings == off).await;
        assert!(clip::fetch(&conn, 6).await.is_err());
        assert_eq!(from_phone(9).await.unwrap(), None);
    }

    #[cfg(unix)]
    fn start_with_taildrop() -> TestHost {
        TestHost::start_with(None, |dir| {
            use std::os::unix::fs::PermissionsExt;
            for name in ["inbox", "out", "Downloads"] {
                std::fs::create_dir(dir.join(name)).unwrap();
            }
            let program = dir.join("tailscale");
            // Another test that starts a process right now must not hold this open for writing.
            std::fs::write(dir.join("script"), TAILSCALE).unwrap();
            let copied = std::process::Command::new("cp")
                .args([dir.join("script"), program.clone()])
                .status();
            assert!(copied.unwrap().success());
            std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
            let status = r#"{"BackendState":"Running","Peer":{"k":{"DNSName":"phone.x.","Online":true,
                "TaildropTarget":1,"TailscaleIPs":["100.64.0.9"]}}}"#;
            std::fs::write(dir.join("status"), status).unwrap();
            let folder = dir.join("Downloads");
            Some(Taildrop { program, folder })
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn files_arrive_whole_and_replace_nothing() {
        let host = start_with_taildrop();
        let downloads = host.dir.join("Downloads");
        let put = |name: &str, text: &str| {
            std::fs::write(host.dir.join("new"), text).unwrap();
            std::fs::rename(host.dir.join("new"), host.dir.join("inbox").join(name)).unwrap();
        };
        let odd = "a as b (3 bytes)\n.tar.gz";
        std::fs::write(downloads.join("photo.jpg"), "mine").unwrap();
        let mut app = App::open(&host).await;
        app.state(|s| s.files.is_some()).await;
        put("photo.jpg", "theirs");
        let received = |n: usize| {
            move |s: &State| {
                s.files
                    .as_ref()
                    .is_some_and(|files| files.received.len() == n)
            }
        };
        app.state(received(1)).await;
        put(odd, "odd");
        let files = app.state(received(2)).await.files.unwrap();
        let read = |name: &str| std::fs::read_to_string(downloads.join(name)).unwrap();
        assert_eq!(read("photo.jpg"), "mine");
        assert_eq!(read("photo (1).jpg"), "theirs");
        assert_eq!(read(odd), "odd");
        assert!(files.received[0].path.ends_with(odd), "newest first");

        // Only half of it came. Taildrop would deliver it again.
        put("part.bin", "whole");
        let failed = app
            .state(|s| s.files.as_ref().unwrap().problem.is_some())
            .await;
        assert_eq!(failed.files.unwrap().received.len(), 2);
        assert!(!downloads.join("part.bin").exists());

        app.send(Request::Set(Settings {
            receive_files: false,
            ..Settings::default()
        }))
        .await;
        app.state(|s| !s.settings.receive_files && s.files.as_ref().unwrap().problem.is_none())
            .await;
        put("later.txt", "later");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(host.dir.join("inbox/later.txt").exists(), "left alone");
        std::fs::remove_file(downloads.join("photo (1).jpg")).unwrap();
        app.send(Request::Set(Settings::default())).await;
        let files = app.state(|s| {
            s.files.as_ref().unwrap().received[0]
                .path
                .ends_with("later.txt")
        });
        assert_eq!(
            files.await.files.unwrap().received.len(),
            2,
            "the deleted one is gone"
        );
        assert!(!downloads.join(".pane-arriving/later.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn files_are_sent_one_transfer_at_a_time() {
        let host = start_with_taildrop();
        let mut app = App::open(&host).await;
        app.state(|s| s.files.is_some()).await;
        app.send(Request::Targets).await;
        let target = loop {
            if let Event::Targets { targets, problem } = app.event().await {
                assert_eq!((targets.len(), problem), (1, None));
                break targets[0].clone();
            }
        };
        let file = |name: &str| {
            let path = host.dir.join(name);
            std::fs::write(&path, name).unwrap();
            path.to_string_lossy().into_owned()
        };
        let send = |paths: Vec<String>| Request::Send {
            target: target.clone(),
            paths,
        };
        app.send(send(vec![file("-a b.txt"), file("c.txt")])).await;
        let transfer = |s: &State| s.files.as_ref().unwrap().transfer.clone();
        app.state(|s| transfer(s).is_some_and(|t| t.sent == 2 && t.failed.is_none()))
            .await;
        assert!(host.dir.join("out/-a b.txt").exists() && host.dir.join("out/c.txt").exists());

        let failed = async |app: &mut App| loop {
            if let Event::Failed { message } = app.event().await {
                return message;
            }
        };
        app.send(send(vec![host.dir.to_string_lossy().into_owned()]))
            .await;
        assert!(failed(&mut app).await.contains("is a folder"));
        app.send(send(vec![file("slow")])).await;
        app.state(|s| transfer(s).is_some_and(|t| t.waiting)).await;
        app.send(send(vec![file("c.txt")])).await;
        assert!(failed(&mut app).await.contains("still being sent"));
        app.send(Request::StopSending).await;
        app.state(|s| transfer(s).is_none()).await;
        let elsewhere = pane_control::Target {
            name: "x".into(),
            address: "100.64.0.10".into(),
        };
        let paths = vec![file("c.txt")];
        app.send(Request::Send {
            target: elsewhere,
            paths,
        })
        .await;
        let why = app
            .state(|s| transfer(s).is_some_and(|t| t.failed.is_some()))
            .await;
        assert_eq!(
            transfer(&why).unwrap().failed.unwrap(),
            "Tailscale says: unknown target"
        );
    }
}
