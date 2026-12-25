//! pane-bench app SCENE                            draw the test page (inside the host's desktop)
//! pane-bench pane URI SCENE SECS LABEL            measure Pane
//! pane-bench stream hevc|h264 SCENE SECS LABEL    measure frames piped in by the Moonlight client

mod analyze;
mod check;
mod app;
mod link;
mod scene;

use std::io::Read;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use analyze::Analyzer;
use pane_client::*;
use pane_proto::{DisplayPreference, PairingUri, VideoCodec};
use scene::{Kind, now_us};

struct Sink {
    tx: Mutex<mpsc::Sender<(Frame, u64)>>,
    feedback: Arc<Mutex<Option<Feedback>>>,
}

impl VideoSink for Sink {
    fn configure(&self, c: StreamConfig, feedback: Feedback) {
        eprintln!("stream {c:?}");
        *self.feedback.lock().unwrap() = Some(feedback);
    }
    fn frame(&self, frame: Frame) {
        let _ = self.tx.lock().unwrap().send((frame, now_us()));
    }
    fn end(&self) {}
}

struct Log(Mutex<mpsc::Sender<u32>>);
impl Events for Log {
    fn on_event(&self, e: ClientEvent) {
        match e {
            ClientEvent::ClipboardImage { id, .. } => drop(self.0.lock().unwrap().send(id)),
            ClientEvent::CursorMoved { .. } | ClientEvent::CursorShape { .. } => {}
            e => eprintln!("event {e:?}"),
        }
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_writer(std::io::stderr).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or_default();
    match arg(0) {
        "check" => check::run(arg(1), arg(2)),
        "look" => check::look(arg(1), arg(2)),
        "link" => link::run(arg(1), arg(2), [arg(3).parse()?, arg(4).parse()?, arg(5).parse()?, arg(6).parse()?]),
        "app" => app::run(Kind::parse(arg(1))),
        "pane" => pane(arg(1), Kind::parse(arg(2)), arg(3).parse()?, arg(4)),
        "stream" => stream(arg(1) == "hevc", Kind::parse(arg(2)), arg(3).parse()?, arg(4)),
        _ => anyhow::bail!("see the source for usage"),
    }
}

fn pane(uri: &str, kind: Kind, secs: u64, label: &str) -> anyhow::Result<()> {
    let uri = PairingUri::parse(uri)?;
    let rt = tokio::runtime::Runtime::new()?;
    let (tx, rx) = mpsc::channel();
    let feedback = Arc::default();
    let sink = Sink { tx: Mutex::new(tx), feedback: Arc::clone(&feedback) };
    let (images_tx, images) = mpsc::channel();
    let client = Arc::new(Client::start(
        rt.handle(),
        ClientConfig {
            addresses: vec![std::env::var("BENCH_HOST").unwrap_or("127.0.0.1".into())],
            port: std::env::var("BENCH_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(uri.port),
            host_fingerprint: uri.fingerprint_sha256,
            identity: pane_transport::Identity::generate("bench")?,
            device_name: "bench".into(),
            decoders: vec![VideoCodec::Hevc.into()],
            display: DisplayPreference::MirrorPhysical,
            mirror_output: None,
            pair_token: uri.token,
            known: true,
            audio: None,
            audio_on: false,
        },
        Arc::new(sink),
        Arc::new(Log(Mutex::new(images_tx))),
    ));
    // With IMAGE=FILE, `run.sh` copies that during the measurement.
    let (fetcher, handle) = (Arc::downgrade(&client), rt.handle().clone());
    std::thread::spawn(move || {
        while let Ok(id) = images.recv() {
            let Some(image) = fetcher.upgrade().map(|c| c.image(id)) else { return };
            let start = Instant::now();
            let got = handle.block_on(image).map(|i| i.len());
            eprintln!("image {got:?} bytes in {:?}", start.elapsed());
        }
    });
    let mut an = Analyzer::new(true, kind);
    let end = Instant::now() + Duration::from_secs(secs);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok((frame, at)) = rx.recv_timeout(left) else { break };
        // Acknowledged after a phone-like decoding time, independent of this PC's analysis.
        let fb = feedback.lock().unwrap().clone().unwrap();
        let (header, arrival) = (frame.header.clone(), frame.arrival);
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(6)).await;
            fb.done(&header, arrival, Some(Duration::from_millis(6)));
        });
        an.push(&mut frame.payload.to_vec(), at);
    }
    eprintln!("{:?}", client.stats());
    an.report(label);
    client.stop();
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}

fn stream(hevc: bool, kind: Kind, secs: u64, label: &str) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut head = [0u8; 12];
        while input.read_exact(&mut head).is_ok() {
            let at = u64::from_le_bytes(head[..8].try_into().unwrap());
            let mut data = vec![0; u32::from_le_bytes(head[8..].try_into().unwrap()) as usize];
            if input.read_exact(&mut data).is_err() || tx.send((data, at)).is_err() {
                return;
            }
        }
    });
    let (mut data, at) = rx.recv()?;
    let mut an = Analyzer::new(hevc, kind);
    an.push(&mut data, at);
    let end = Instant::now() + Duration::from_secs(secs);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok((mut data, at)) = rx.recv_timeout(left) else { break };
        an.push(&mut data, at);
    }
    an.report(label);
    Ok(())
}
