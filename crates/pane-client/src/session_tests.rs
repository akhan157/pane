use super::*;
use bytes::Bytes;
use pane_proto::FrameKind;
use pane_transport::{FrameSender, make_server_endpoint, peer_fingerprint};

#[derive(Default)]
struct Sink {
    frames: Mutex<Vec<u64>>,
    feedback: Mutex<Option<Feedback>>,
    refuse_hevc: bool,
}

impl VideoSink for Sink {
    fn configure(&self, config: StreamConfig, feedback: Feedback) {
        if self.refuse_hevc && config.codec == VideoCodec::Hevc {
            feedback.codec_unsupported();
        }
        *lock(&self.feedback) = Some(feedback);
    }
    fn frame(&self, frame: Frame) {
        lock(&self.frames).push(frame.header.frame_id);
        let feedback = lock(&self.feedback).clone().unwrap();
        feedback.done(&frame.header, frame.arrival, Some(Duration::from_millis(1)));
    }
    fn end(&self) {}
}

struct EventLog(mpsc::UnboundedSender<ClientEvent>);

impl Events for EventLog {
    fn on_event(&self, event: ClientEvent) {
        let _ = self.0.send(event);
    }
}

struct Pc {
    endpoint: quinn::Endpoint,
    identity: Identity,
}

struct Accepted {
    conn: quinn::Connection,
    tx: quinn::SendStream,
    rx: quinn::RecvStream,
    hello: ClientHello,
}

impl Pc {
    fn new() -> Self {
        let identity = Identity::generate("pc").unwrap();
        let endpoint = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        Self { endpoint, identity }
    }

    /// The next connection that is really used: the client drops those that lose a race.
    async fn accept(&self) -> Accepted {
        let (conn, tx, mut rx) = loop {
            let Ok(conn) = self.endpoint.accept().await.unwrap().await else {
                continue;
            };
            if let Ok((tx, rx)) = conn.accept_bi().await {
                break (conn, tx, rx);
            }
        };
        let ControlMessage::ClientHello(hello) = read_control(&mut rx).await.unwrap() else {
            panic!("no hello")
        };
        Accepted {
            conn,
            tx,
            rx,
            hello,
        }
    }

    fn client(&self, sink: Arc<Sink>) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        // The first address never answers.
        self.client_for(["192.0.2.1", "127.0.0.1"], sink)
    }

    fn client_for(
        &self,
        addresses: [&str; 2],
        sink: Arc<Sink>,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        self.start(addresses, sink, true)
    }

    fn start(
        &self,
        addresses: [&str; 2],
        sink: Arc<Sink>,
        known: bool,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let config = ClientConfig {
            addresses: addresses.map(String::from).to_vec(),
            port: self.endpoint.local_addr().unwrap().port(),
            host_fingerprint: self.identity.fingerprint_sha256,
            identity: Identity::generate("phone").unwrap(),
            device_name: "phone".into(),
            decoders: vec![VideoCodec::Hevc.into(), VideoCodec::H264.into()],
            display: DisplayPreference::MirrorPhysical,
            mirror_output: None,
            pair_token: Some("t".into()),
            known,
            audio: None,
            audio_on: false,
        };
        let handle = tokio::runtime::Handle::current();
        (
            Client::start(&handle, config, sink, Arc::new(EventLog(tx))),
            rx,
        )
    }
}

impl Accepted {
    async fn greet(&mut self, epoch: u32) {
        let hello = ServerHello {
            protocol_version: PROTOCOL_VERSION,
            host_name: "pc".into(),
            selected_codec: self.hello.decoders[0].codec,
            logical_width: 100,
            logical_height: 100,
            coded_width: 100,
            coded_height: 100,
            session_epoch: epoch,
            efficiency_profile_active: false,
            desktop_resumed: false,
            outputs: vec![],
            audio: false,
            offers: Default::default(),
        };
        write_control(&mut self.tx, &ControlMessage::ServerHello(hello))
            .await
            .unwrap();
    }

    async fn video(&self, epoch: u32, id: u64, race: bool) {
        let header = VideoFrameHeader {
            session_epoch: epoch,
            frame_id: id,
            reference_frame_id: id - 1,
            kind: if id == 1 {
                FrameKind::Keyframe
            } else {
                FrameKind::Delta
            },
            last_input_seq: 0,
            capture_us: 1,
            encode_done_us: 2,
            payload_len: 3,
            damage: vec![],
        };
        let payload = Bytes::from_static(b"abc");
        FrameSender::new(self.conn.clone())
            .send(&header, payload, race)
            .await
            .unwrap();
    }

    async fn next(&mut self) -> ControlMessage {
        tokio::time::timeout(Duration::from_secs(5), read_control(&mut self.rx))
            .await
            .expect("client went silent")
            .unwrap()
    }
}

async fn next(rx: &mut mpsc::UnboundedReceiver<ClientEvent>) -> ClientEvent {
    tokio::time::timeout(Duration::from_secs(12), rx.recv())
        .await
        .expect("no event")
        .expect("client gone")
}

#[tokio::test]
async fn streams_acks_everything_and_ends_once() {
    let pc = Pc::new();
    let sink = Arc::new(Sink::default());
    let (client, mut events) = pc.client(Arc::clone(&sink));
    let mut a = pc.accept().await;
    assert_eq!(a.hello.pair_token.as_deref(), Some("t"));
    // Video of a new stream may overtake its announcement on the control stream.
    a.video(1, 1, true).await;
    a.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
    for id in 2..=30 {
        a.video(1, id, id % 2 == 0).await;
    }
    for id in 1..=30 {
        match a.next().await {
            ControlMessage::FrameAck(ack) => assert_eq!((ack.frame_id, ack.dropped), (id, false)),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(*lock(&sink.frames), (1..=30).collect::<Vec<_>>());

    client.stop();
    assert!(matches!(
        next(&mut events).await,
        ClientEvent::Ended {
            reason: EndReason::Closed,
            ..
        }
    ));
    drop(client);
    let after = tokio::time::timeout(Duration::from_secs(3), events.recv()).await;
    assert!(
        after.expect("event channel closes").is_none(),
        "nothing after the end"
    );
}

#[tokio::test]
async fn reconnects_with_latest_display_and_without_token() {
    let pc = Pc::new();
    let (client, mut events) = pc.client(Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));

    let folded = DisplayPreference::IsolatedVirtual {
        width: 1080,
        height: 2520,
        refresh_mhz: 120_000,
        scale_percent: 200,
    };
    client.set_paused(true);
    client.set_display(folded, None);
    assert!(matches!(
        a.next().await,
        ControlMessage::SessionPause { paused: true }
    ));
    assert!(matches!(a.next().await, ControlMessage::Reconfigure { .. }));
    a.conn.close(CLOSE_SHUTDOWN.into(), b"restarting");
    assert!(matches!(next(&mut events).await, ClientEvent::Reconnecting));

    let mut b = pc.accept().await;
    assert_eq!(
        (b.hello.display, b.hello.pair_token.clone()),
        (folded, None)
    );
    b.greet(2).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
    assert!(matches!(
        b.next().await,
        ControlMessage::SessionPause { paused: true }
    ));

    b.conn.close(CLOSE_REPLACED.into(), b"");
    assert!(matches!(
        next(&mut events).await,
        ClientEvent::Ended {
            reason: EndReason::Replaced,
            ..
        }
    ));
}

#[tokio::test]
async fn waits_in_the_background_and_reconnects_on_return() {
    let pc = Pc::new();
    let (client, mut events) = pc.client(Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
    client.set_paused(true);
    a.conn.close(CLOSE_SHUTDOWN.into(), b"");
    // The one try that is made right away fails as well.
    let b = pc.accept().await;
    b.conn.close(CLOSE_SHUTDOWN.into(), b"");
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), pc.accept())
            .await
            .is_err()
    );

    client.set_paused(false);
    let mut c = tokio::time::timeout(Duration::from_millis(500), pc.accept())
        .await
        .expect("reconnects");
    c.greet(2).await;
    while !matches!(next(&mut events).await, ClientEvent::Streaming(_)) {}
}

#[tokio::test]
async fn returning_while_connecting_does_not_pause_the_picture() {
    let pc = Pc::new();
    let (client, mut events) = pc.client(Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
    client.set_paused(true);
    a.conn.close(CLOSE_SHUTDOWN.into(), b"");

    // The PC has the hello but has not answered when the user comes back.
    let mut b = pc.accept().await;
    client.set_paused(false);
    b.greet(2).await;
    while !matches!(next(&mut events).await, ClientEvent::Streaming(_)) {}
    client.set_display(DisplayPreference::MirrorPhysical, Some("next".into()));
    assert!(matches!(b.next().await, ControlMessage::Reconfigure { .. }));
}

#[tokio::test]
async fn unsupported_codec_is_renegotiated() {
    let pc = Pc::new();
    let sink = Arc::new(Sink {
        refuse_hevc: true,
        ..Sink::default()
    });
    let (_client, _events) = pc.client(sink);
    let mut first = pc.accept().await;
    first.greet(1).await;
    assert_eq!(
        pc.accept().await.hello.decoders,
        vec![VideoCodec::H264.into()]
    );
}

#[tokio::test]
async fn notices_quickly_when_the_pc_becomes_reachable() {
    let mut pc = Pc::new();
    let addr = pc.endpoint.local_addr().unwrap();
    let late = format!("127.0.0.2:{}", addr.port()).parse().unwrap();
    let (_client, _events) = pc.client_for(["192.0.2.1", "127.0.0.2"], Arc::default());
    // QUIC on its own would try at 0.25, 1.25 and 3.25 seconds.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    pc.endpoint = make_server_endpoint(late, &pc.identity).unwrap();
    tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("connects");
}

#[tokio::test]
async fn returns_to_a_better_route_that_is_slow_to_come_up() {
    let mut pc = Pc::new();
    let (client, mut events) = pc.client_for(["127.0.0.2", "127.0.0.1"], Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    next(&mut events).await;

    client.network_changed();
    // Only the address already in use answers at first.
    let moved = tokio::time::timeout(Duration::from_millis(1200), pc.accept()).await;
    assert!(moved.is_err());
    let port = pc.endpoint.local_addr().unwrap().port();
    let better = format!("127.0.0.2:{port}").parse().unwrap();
    pc.endpoint = make_server_endpoint(better, &pc.identity).unwrap();
    let mut b = tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("moves over");
    b.greet(2).await;
    while !matches!(next(&mut events).await, ClientEvent::Streaming(_)) {}
}

#[tokio::test]
async fn changes_the_route_before_the_pc_has_said_hello() {
    let mut pc = Pc::new();
    let (client, mut events) = pc.client_for(["127.0.0.2", "127.0.0.1"], Arc::default());
    // Waits for approval, say.
    let _a = pc.accept().await;
    let port = pc.endpoint.local_addr().unwrap().port();
    let better = format!("127.0.0.2:{port}").parse().unwrap();
    pc.endpoint = make_server_endpoint(better, &pc.identity).unwrap();
    client.network_changed();
    let mut b = tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("moves over");
    b.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
}

#[tokio::test]
async fn survives_moving_to_another_network() {
    let pc = Pc::new();
    let (client, mut events) = pc.client(Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    next(&mut events).await;
    let before = a.conn.remote_address();
    client.network_changed();
    assert!(matches!(
        a.next().await,
        ControlMessage::RequestKeyframe { session_epoch: 0 }
    ));
    client.send(ControlMessage::ClipboardText {
        text: "still here".into(),
    });
    assert!(matches!(
        a.next().await,
        ControlMessage::ClipboardText { .. }
    ));
    assert_ne!(a.conn.remote_address(), before);
}

#[tokio::test]
async fn impostor_and_silence_are_told_apart() {
    let pc = Pc::new();
    let mut other = Pc::new();
    // Same address, different certificate.
    other.identity = Identity::generate("x").unwrap();
    let impostor = Pc {
        endpoint: pc.endpoint.clone(),
        identity: other.identity,
    };
    let (_client, mut events) = impostor.client(Arc::default());
    let accept = tokio::spawn(async move { pc.endpoint.accept().await.unwrap().await });
    match next(&mut events).await {
        ClientEvent::Ended { reason, .. } => assert_eq!(reason, EndReason::WrongHost),
        other => panic!("{other:?}"),
    }
    let _ = accept.await;
}

#[tokio::test]
async fn an_address_that_fails_at_once_does_not_end_the_search() {
    let mut pc = Pc::new();
    let port = pc.endpoint.local_addr().unwrap().port();
    let late = format!("127.0.0.2:{port}").parse().unwrap();
    // IPv6 cannot be reached from an IPv4 socket.
    let (_client, _events) = pc.client_for(["::1", "127.0.0.2"], Arc::default());
    tokio::time::sleep(Duration::from_millis(1400)).await;
    pc.endpoint = make_server_endpoint(late, &pc.identity).unwrap();
    tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("connects");
}

#[tokio::test]
async fn a_pc_known_by_name_is_followed_as_well() {
    let mut pc = Pc::new();
    let (client, mut events) = pc.client_for(["127.0.0.2", "localhost"], Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    next(&mut events).await;
    let port = pc.endpoint.local_addr().unwrap().port();
    let better = format!("127.0.0.2:{port}").parse().unwrap();
    pc.endpoint = make_server_endpoint(better, &pc.identity).unwrap();
    client.network_changed();
    tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("moves over");
}

/// Whether the client shows a code, having been sent `commitment` and then `nonce`.
async fn code_shown(commitment: [u8; 32], nonce: [u8; 32]) -> (Option<String>, String) {
    let pc = Pc::new();
    let (_client, mut events) = pc.client(Arc::new(Sink::default()));
    let mut session = pc.accept().await;
    let commit = ControlMessage::AuthCommit { commitment };
    write_control(&mut session.tx, &commit).await.unwrap();
    let ControlMessage::AuthNonce { nonce: theirs } = session.next().await else {
        panic!("no number")
    };
    // Asking again must not get a second one.
    write_control(&mut session.tx, &commit).await.unwrap();
    let pending = ControlMessage::AuthPending { nonce };
    write_control(&mut session.tx, &pending).await.unwrap();
    let phone = peer_fingerprint(&session.conn).unwrap();
    let expected = pairing_code(&pc.identity.fingerprint_sha256, &phone, &nonce, &theirs);
    match next(&mut events).await {
        ClientEvent::AwaitingApproval { code } => (Some(code), expected),
        ClientEvent::Ended { .. } => (None, expected),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn works_out_the_code_itself() {
    let (shown, expected) = code_shown(commit_to(&[7; 32]), [7; 32]).await;
    assert_eq!(shown, Some(expected));
    // A PC that changes its mind after it has seen the number of this device.
    assert_eq!(code_shown(commit_to(&[7; 32]), [8; 32]).await.0, None);
}

/// Anyone on the network can announce the PC's key with an address of their own.
#[tokio::test]
async fn an_impostor_at_one_address_does_not_hide_the_pc() {
    let pc = Pc::new();
    let other = Pc::new();
    let fake = other.endpoint.local_addr().unwrap().to_string();
    let accept = tokio::spawn(async move {
        while let Some(incoming) = other.endpoint.accept().await {
            let _ = incoming.await;
        }
    });
    let (client, mut events) = pc.client_for([&fake, "127.0.0.1"], Arc::default());
    let mut a = pc.accept().await;
    a.greet(1).await;
    assert!(matches!(next(&mut events).await, ClientEvent::Streaming(_)));
    assert_eq!(client.remote(), Some(pc.endpoint.local_addr().unwrap()));

    // Nor while the PC is away for a moment.
    a.conn.close(CLOSE_SHUTDOWN.into(), b"restarting");
    pc.endpoint.set_server_config(None);
    assert!(matches!(next(&mut events).await, ClientEvent::Reconnecting));
    let ended = async {
        loop {
            if let ClientEvent::Ended { reason, .. } = events.recv().await.unwrap() {
                return reason;
            }
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
    assert!(ended.is_err(), "ended: {ended:?}");
    accept.abort();
}

/// A fake PC can also pretend that somebody has allowed this device.
#[tokio::test]
async fn nothing_is_exchanged_with_a_pc_the_user_has_not_confirmed() {
    for asks in [false, true] {
        let pc = Pc::new();
        let sink = Arc::new(Sink::default());
        let (client, mut events) = pc.start(["192.0.2.1", "127.0.0.1"], Arc::clone(&sink), false);
        let mut a = pc.accept().await;
        let text = "planted".into();
        write_control(&mut a.tx, &ControlMessage::ClipboardText { text })
            .await
            .unwrap();
        if asks {
            let nonce = [7; 32];
            let commitment = commit_to(&nonce);
            write_control(&mut a.tx, &ControlMessage::AuthCommit { commitment })
                .await
                .unwrap();
            write_control(&mut a.tx, &ControlMessage::AuthPending { nonce })
                .await
                .unwrap();
        }
        a.greet(1).await;
        a.video(1, 1, false).await;
        client.send(ControlMessage::ClipboardText {
            text: "secret".into(),
        });
        if asks {
            let event = next(&mut events).await;
            assert!(
                matches!(event, ClientEvent::AwaitingApproval { .. }),
                "{event:?}"
            );
        }
        match next(&mut events).await {
            ClientEvent::Ended { reason, .. } => assert_eq!(reason, EndReason::Unconfirmed),
            other => panic!("{other:?}"),
        }
        assert!(lock(&sink.feedback).is_none() && lock(&sink.frames).is_empty());
        while let Ok(msg) = read_control(&mut a.rx).await {
            assert!(matches!(msg, ControlMessage::AuthNonce { .. }), "{msg:?}");
        }
    }
}

#[tokio::test]
async fn hearsay_neither_delays_nor_explains_anything() {
    let other = Pc::new();
    let fake = other.endpoint.local_addr().unwrap().to_string();
    let accept = tokio::spawn(async move {
        while let Some(incoming) = other.endpoint.accept().await {
            let _ = incoming.await;
        }
    });
    // The PC comes up later than a wrong key would allow for.
    let mut pc = Pc::new();
    let port = pc.endpoint.local_addr().unwrap().port();
    let late = format!("127.0.0.2:{port}").parse().unwrap();
    let (_client, _events) = pc.client_for([&fake, "127.0.0.2"], Arc::default());
    tokio::time::sleep(Duration::from_secs(5)).await;
    pc.endpoint = make_server_endpoint(late, &pc.identity).unwrap();
    tokio::time::timeout(Duration::from_secs(1), pc.accept())
        .await
        .expect("still looking");

    let (_client, mut events) = pc.client_for([&fake, "192.0.2.1"], Arc::default());
    match next(&mut events).await {
        ClientEvent::Ended { reason, .. } => assert_eq!(reason, EndReason::Unreachable),
        other => panic!("{other:?}"),
    }
    accept.abort();
}
