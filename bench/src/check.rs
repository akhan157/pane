//! End-to-end check of an isolated desktop: text-field detection, typing, clipboard, pointer,
//! resizing and coming back to a desktop that was left running.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use pane_client::*;
use pane_proto::{ControlMessage as M, DisplayPreference, MouseButton, PairingUri, VideoCodec};

/// Some picture.
const ICON: &[u8] = b"\x89PNG not really one";

struct Tap(Mutex<mpsc::Sender<ClientEvent>>);
impl Events for Tap {
    fn on_event(&self, e: ClientEvent) {
        let _ = self.0.lock().unwrap().send(e);
    }
    fn read_image(&self, id: u32) -> Option<Vec<u8>> {
        println!("     the PC fetches image {id}");
        (id == 77).then(|| ICON.to_vec())
    }
}

/// Acknowledges frames without looking at them, and records the stream.
struct Eat(Mutex<Option<Feedback>>, PathBuf);
impl VideoSink for Eat {
    fn configure(&self, c: StreamConfig, f: Feedback) {
        println!("     stream {}x{}", c.width, c.height);
        *self.0.lock().unwrap() = Some(f);
        let _ = std::fs::write(&self.1, []);
    }
    fn frame(&self, frame: Frame) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(&self.1) {
            let _ = f.write_all(&frame.payload);
        }
        let f = self.0.lock().unwrap().clone().unwrap();
        f.done(&frame.header, frame.arrival, Some(Duration::from_millis(1)));
    }
    fn end(&self) {}
}

struct Checks {
    failed: usize,
    events: mpsc::Receiver<ClientEvent>,
}

impl Checks {
    fn report(&mut self, name: &str, ok: bool, detail: impl std::fmt::Debug) {
        self.failed += !ok as usize;
        println!("{} {name}{}", if ok { "ok  " } else { "FAIL" }, if ok { String::new() } else { format!(": {detail:?}") });
    }

    fn event<T>(&mut self, name: &str, secs: u64, mut f: impl FnMut(&ClientEvent) -> Option<T>) -> Option<T> {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut seen = Vec::new();
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let Ok(e) = self.events.recv_timeout(left) else { break };
            if let Some(v) = f(&e) {
                self.report(name, true, ());
                return Some(v);
            }
            if !matches!(e, ClientEvent::CursorMoved { .. } | ClientEvent::CursorShape { .. }) {
                seen.push(e);
            }
        }
        self.report(name, false, seen);
        None
    }

    fn file(&mut self, name: &str, path: &Path, want: &str) {
        let end = Instant::now() + Duration::from_secs(3);
        let mut got = String::new();
        while Instant::now() < end && got != want {
            got = std::fs::read_to_string(path).unwrap_or_default();
            std::thread::sleep(Duration::from_millis(20));
        }
        self.report(name, got == want, got);
    }
}

/// As small a decoder as MAX=LONGxSHORT says.
fn limited() -> pane_proto::Decoder {
    let mut decoder = pane_proto::Decoder::from(VideoCodec::Hevc);
    if let Some((long, short)) = std::env::var("MAX").ok().as_deref().and_then(|m| m.split_once('x')) {
        (decoder.max_long, decoder.max_short) = (long.parse().unwrap(), short.parse().unwrap());
    }
    decoder
}

/// Records an isolated desktop the size of a Fold for a few seconds, to compare its colors.
/// Streams for six seconds and keeps the video. Meanwhile it does what it is told on stdin:
/// `click X Y` (0 to 1), `key EVDEV_CODE` or `type TEXT`.
pub fn look(uri: &str, out: &str) -> anyhow::Result<()> {
    let (uri, out) = (PairingUri::parse(uri)?, PathBuf::from(out));
    std::fs::create_dir_all(&out)?;
    let rt = tokio::runtime::Runtime::new()?;
    let (tx, _events) = mpsc::channel();
    let client = Client::start(
        rt.handle(),
        ClientConfig {
            addresses: vec!["127.0.0.1".into()],
            port: uri.port,
            host_fingerprint: uri.fingerprint_sha256,
            identity: pane_transport::Identity::generate("look")?,
            device_name: "look".into(),
            decoders: vec![limited(), VideoCodec::H264.into()],
            display: match std::env::var("MODE").as_deref() {
                Ok("mirror") => DisplayPreference::MirrorPhysical,
                Ok("extra") => DisplayPreference::VirtualMatched { width: 1968, height: 2184, refresh_mhz: 120_000, scale_percent: 175 },
                _ => DisplayPreference::IsolatedVirtual { width: 1968, height: 2184, refresh_mhz: 60_000, scale_percent: 175 },
            },
            mirror_output: None,
            pair_token: uri.token,
            known: true,
            audio: None,
            audio_on: false,
        },
        Arc::new(Eat(Mutex::new(None), out.join("video.hevc"))),
        Arc::new(Tap(Mutex::new(tx))),
    );
    let end = Instant::now() + Duration::from_secs(6);
    let (told, tasks) = mpsc::channel();
    std::thread::spawn(move || std::io::stdin().lines().map_while(Result::ok).try_for_each(|line| told.send(line)));
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok(line) = tasks.recv_timeout(left) else {
            std::thread::sleep(end.saturating_duration_since(Instant::now()));
            break;
        };
        let words: Vec<_> = line.split(' ').collect();
        if let Some(text) = line.strip_prefix("type ") {
            client.send(M::ImeCommit { seq: client.next_seq(), focus_generation: 0, text: text.into() });
            continue;
        }
        let norm = |i: usize| (words[i].parse::<f64>().unwrap() * 65535.0) as u16;
        for pressed in [true, false] {
            client.send(match words[0] {
                "click" => M::PointerButton { seq: client.next_seq(), norm_x: norm(1), norm_y: norm(2), button: MouseButton::Left, pressed },
                _ => M::Key { seq: client.next_seq(), evdev_code: words[1].parse().unwrap(), pressed },
            });
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    client.end_desktop();
    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}

pub fn run(uri: &str, out: &str) -> anyhow::Result<()> {
    let (uri, out) = (PairingUri::parse(uri)?, PathBuf::from(out));
    let rt = tokio::runtime::Runtime::new()?;
    let key = out.join("phone.der");
    let display = |width, height| DisplayPreference::IsolatedVirtual { width, height, refresh_mhz: 60_000, scale_percent: 150 };
    let connect = |token: Option<String>| {
        let (tx, events) = mpsc::channel();
        let client = Client::start(
            rt.handle(),
            ClientConfig {
                addresses: vec!["127.0.0.1".into()],
                port: uri.port,
                host_fingerprint: uri.fingerprint_sha256,
                identity: pane_transport::Identity::load_or_generate(&key, "check").unwrap(),
                device_name: "check".into(),
                decoders: vec![VideoCodec::Hevc.into()],
                display: display(1200, 1600),
                mirror_output: None,
                pair_token: token,
                known: true,
                audio: None, audio_on: false,
            },
            Arc::new(Eat(Mutex::new(None), out.join("video.hevc"))),
            Arc::new(Tap(Mutex::new(tx))),
        );
        (client, events)
    };
    let (client, events) = connect(uri.token.clone());
    let mut c = Checks { failed: 0, events };
    let streaming = |e: &ClientEvent| match e {
        ClientEvent::Streaming(h) => Some(h.clone()),
        _ => None,
    };
    c.event("isolated desktop starts", 15, streaming);

    // The daemon logs the socket name of the desktop.
    let log = std::fs::read_to_string(out.join("host"))?;
    let socket = log.rsplit("separate_desktop: Some(\"").next().and_then(|s| s.split('"').next()).unwrap_or_default().to_string();
    println!("     socket {socket}");
    let inside = |cmd: &str| {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).env("WAYLAND_DISPLAY", &socket).env_remove("DISPLAY").env("GDK_BACKEND", "wayland");
        c
    };
    let text = out.join("text");
    let app = concat!(env!("CARGO_MANIFEST_DIR"), "/check_app.py");
    let mut window = inside(&format!("exec python3 {app} {}", text.display())).spawn()?;
    let focus = |e: &ClientEvent| match e {
        ClientEvent::Focus { generation, editable: true, .. } => Some(*generation),
        _ => None,
    };
    let generation = c.event("text field is noticed", 8, focus).unwrap_or(0);

    let commit = |s: &str| client.send(M::ImeCommit { seq: client.next_seq(), focus_generation: generation, text: s.into() });
    commit("héllo wörld 👋 日本");
    c.file("typing any language", &text, "héllo wörld 👋 日本");
    client.send(M::ImeDeleteSurrounding { seq: client.next_seq(), focus_generation: generation, before_bytes: 6, after_bytes: 0, before_chars: 2, after_chars: 0 });
    c.file("autocorrect can replace text", &text, "héllo wörld 👋 ");
    let press = |code: u16| {
        for pressed in [true, false] {
            client.send(M::Key { seq: client.next_seq(), evdev_code: code, pressed });
        }
    };
    press(14);
    press(14);
    press(30);
    c.file("hardware keys", &text, "héllo wörld a");
    press(28);
    c.file("enter key", &text.with_file_name("text.enter"), "yes");
    // Many quick keystrokes must neither get lost nor swap places.
    let long: String = (0..150).map(|i| char::from(b'a' + i % 26)).collect();
    for ch in long.chars() {
        commit(&ch.to_string());
    }
    c.file("fast typing keeps order", &text, &format!("héllo wörld a{long}"));

    client.send(M::ClipboardText { text: "from phone ✓".into() });
    std::thread::sleep(Duration::from_millis(400));
    let pasted = inside("timeout 2 wl-paste -n").output()?.stdout;
    c.report("clipboard: phone to PC", pasted == "from phone ✓".as_bytes(), String::from_utf8_lossy(&pasted));
    inside("printf 'from pc ✓' | timeout 2 wl-copy").status()?;
    c.event("clipboard: PC to phone", 3, |e| matches!(e, ClientEvent::Clipboard(t) if t == "from pc ✓").then_some(()));

    let copy = |mime: &str, file: &Path| inside(&format!("timeout 20 wl-copy -t {mime} <{}", file.display())).status();
    let image: Vec<u8> = (0..3_000_000u32).map(|i| (i ^ (i >> 9)) as u8).collect();
    let file = out.join("image");
    std::fs::write(&file, &image)?;
    copy("image/png", &file)?;
    let announced = |e: &ClientEvent| match e {
        ClientEvent::ClipboardImage { id, .. } => Some(*id),
        _ => None,
    };
    let id = c.event("image: PC announces it", 3, announced).unwrap_or(0);
    let got = rt.block_on(client.image(id));
    c.report("image: PC to phone", got.as_ref().is_ok_and(|g| *g == image), got.map(|g| g.len()));
    copy("x-kde-passwordManagerHint", &file)?;
    std::thread::sleep(Duration::from_millis(300));
    c.report("image: gone once something else is copied", rt.block_on(client.image(id)).is_err(), ());
    client.send(M::ClipboardImage { id: 77, mime: "image/png".into() });
    std::thread::sleep(Duration::from_millis(400));
    for _ in 0..2 {
        let pasted = inside("timeout 5 wl-paste -t image/png").output()?.stdout;
        c.report("image: phone to PC", pasted == ICON, pasted.len());
    }
    client.send(M::ClipboardImage { id: 78, mime: "image/png".into() });
    std::thread::sleep(Duration::from_millis(400));
    let pasted = inside("timeout 5 wl-paste -t image/png").output()?.stdout;
    c.report("image: a program is not left waiting for one that is gone", pasted.is_empty(), pasted.len());
    let echo = c.events.try_iter().any(|e| announced(&e).is_some());
    c.report("image: ours is not announced back", !echo, ());

    for (x, y) in [(20_000, 20_000), (32_000, 40_000)] {
        client.pointer_move(x, y);
        std::thread::sleep(Duration::from_millis(60));
    }
    c.event("pointer moves", 2, |e| {matches!(e, ClientEvent::CursorMoved { norm_x, norm_y, .. } if norm_x.abs_diff(32_000) < 200 && norm_y.abs_diff(40_000) < 200).then_some(())});
    for pressed in [true, false] {
        client.send(M::PointerButton { seq: client.next_seq(), norm_x: 32_000, norm_y: 40_000, button: MouseButton::Left, pressed });
    }
    c.file("click lands", &text.with_file_name("text.click"), "yes");

    client.set_display(display(1600, 1200), None);
    let hello = c.event("unfolding resizes the desktop", 8, streaming);
    c.report("new size is used", hello.as_ref().is_some_and(|h| (h.coded_width, h.coded_height) == (1600, 1200)), &hello);
    c.report("app survived resizing", window.try_wait()?.is_none(), ());

    std::thread::sleep(Duration::from_millis(700));
    client.stop();
    std::thread::sleep(Duration::from_millis(1200));
    c.report("app keeps running after leaving", window.try_wait()?.is_none(), ());
    drop(client);
    let (client, events) = connect(None);
    c.events = events;
    let hello = c.event("coming back without a token", 10, streaming);
    c.report("same desktop is resumed", hello.is_some_and(|h| h.desktop_resumed), ());
    c.event("text field is noticed again", 5, focus);
    client.end_desktop();
    c.event("ending the desktop ends the session", 4, |e| matches!(e, ClientEvent::Ended { reason: EndReason::Closed, .. }).then_some(()));
    std::thread::sleep(Duration::from_millis(1000));
    c.report("ending the desktop closes its apps", window.try_wait()?.is_some(), ());
    let _ = window.kill();
    println!("RESULT {} failed", c.failed);
    Ok(())
}
