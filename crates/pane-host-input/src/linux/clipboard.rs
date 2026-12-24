//! KDE Wayland clipboard bridge with strict `x-kde-passwordManagerHint`
//! filtering.
//!
//! Primary backend: native Wayland `ext_data_control_manager_v1` (event-driven,
//! zero subprocess overhead).
//! Fallback backend: `wl-copy` / `wl-paste` CLI when `ext_data_control_manager_v1`
//! is unavailable.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};

use crate::clip::{Copied, CopiedImage, IMAGE_MIMES, ImageSource, next_image_id};

/// Marks what this bridge offers, to recognize it without reading it.
const OWN_MIME: &str = "application/x-pane-clipboard";
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// KDE Plasma / Klipper / KeePassXC / Bitwarden MIME marker for sensitive
/// password-manager clipboard entries.
pub const PASSWORD_MANAGER_HINT_MIME: &str = "x-kde-passwordManagerHint";

const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const PREFERRED_TEXT_MIMES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackend {
    ExtDataControl,
    WlClipboardCli,
}

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("wayland clipboard unavailable: {0}")]
    Wayland(String),
    #[error("wl-copy/wl-paste command failed: {0}")]
    Cli(String),
    #[error("clipboard bridge is shut down")]
    Closed,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Returns `true` if the offered MIME types include KDE's password manager
/// secret hint (`x-kde-passwordManagerHint`), meaning the clipboard entry MUST
/// NOT be read or synced to the remote client.
pub fn should_skip_mime_types<'a, I>(mimes: I) -> bool
where
    I: IntoIterator<Item = &'a str>,
{
    mimes.into_iter().any(|mime| {
        let trimmed = mime.trim();
        trimmed.eq_ignore_ascii_case(PASSWORD_MANAGER_HINT_MIME)
            || trimmed.eq_ignore_ascii_case("application/x-kde-passwordManagerHint")
    })
}

/// Picks the highest-priority UTF-8 text MIME type from an offer list,
/// returning `None` if `should_skip_mime_types` triggers or no text MIME exists.
pub fn select_best_text_mime(mimes: &[String]) -> Option<&str> {
    if should_skip_mime_types(mimes.iter().map(String::as_str)) {
        return None;
    }
    for wanted in PREFERRED_TEXT_MIMES {
        if let Some(found) = mimes.iter().find(|m| m.trim().eq_ignore_ascii_case(wanted)) {
            return Some(found.trim());
        }
    }
    None
}

/// The image format to announce. Text wins: spreadsheets offer a picture of the cells as well.
fn select_image_mime(mimes: &[String]) -> Option<&'static str> {
    if should_skip_mime_types(mimes.iter().map(String::as_str))
        || select_best_text_mime(mimes).is_some()
    {
        return None;
    }
    let offered = |wanted: &&str| mimes.iter().any(|m| m.trim().eq_ignore_ascii_case(wanted));
    IMAGE_MIMES.into_iter().find(offered)
}

/// Reads until the other program closes its end, but does not wait forever for one that hangs.
fn read_image(fd: OwnedFd) -> Option<Vec<u8>> {
    let mut file = File::from(fd);
    let mut image = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let mut poll = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, 10_000) } <= 0 {
            return None;
        }
        match file.read(&mut chunk).ok()? {
            0 => return (!image.is_empty()).then_some(image),
            n => image.extend_from_slice(&chunk[..n]),
        }
        if image.len() > MAX_IMAGE_BYTES {
            debug!("The copied image is too large to share");
            return None;
        }
    }
}

/// An image that is on the other device until something here wants it.
struct RemoteImage {
    mime: String,
    source: ImageSource,
    /// Several programs may ask at once; they share one transfer.
    fetched: Mutex<Option<Arc<Vec<u8>>>>,
}

impl RemoteImage {
    fn get(&self, mime: &str) -> Option<Arc<Vec<u8>>> {
        let image = {
            let mut fetched = self.fetched.lock().unwrap_or_else(|e| e.into_inner());
            if fetched.is_none() {
                *fetched = (self.source)().map(Arc::new);
            }
            fetched.clone()?
        };
        if mime == self.mime {
            return Some(image);
        }
        // Many programs only take PNG, while photos are JPEG.
        let mut png = io::Cursor::new(Vec::new());
        image::load_from_memory(&image)
            .and_then(|i| i.write_to(&mut png, image::ImageFormat::Png))
            .inspect_err(|err| warn!("Could not convert the image: {err}"))
            .ok()?;
        Some(Arc::new(png.into_inner()))
    }
}

#[derive(Clone)]
enum Offered {
    Text(String),
    Image(Arc<RemoteImage>),
}

fn make_nonblocking_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

fn make_blocking_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

enum ControlCmd {
    Offer(Offered),
    /// Reads the image copied here, if it still is the one with this number.
    ReadImage(u32, std::sync::mpsc::Sender<OwnedFd>),
    Shutdown,
}

/// Active KDE Wayland clipboard bridge.
///
/// Emits remote-bound clipboard text changes on the returned `mpsc::Receiver<Copied>`
/// (filtering out `x-kde-passwordManagerHint` entries and self-echoes) and accepts
/// incoming content via [`ClipboardBridge::set_text`] and [`ClipboardBridge::set_image`].
pub struct ClipboardBridge {
    backend: ClipboardBackend,
    cmd_tx: Option<std::sync::mpsc::Sender<ControlCmd>>,
    wake_write: Option<Arc<OwnedFd>>,
    last_local_text: Arc<Mutex<Option<String>>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardBridge {
    /// Bridges the main desktop's clipboard, falling back to `wl-copy`/`wl-paste` when the
    /// compositor does not offer `ext_data_control_manager_v1`.
    pub fn start() -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| ClipboardError::Wayland(format!("connect_to_env: {e}")))?;
        let (out_tx, out_rx) = mpsc::channel::<Copied>(32);
        match Self::start_ext_data_control(conn, out_tx.clone()) {
            Ok(bridge) => Ok((bridge, out_rx)),
            Err(err) => {
                warn!(
                    "ext_data_control_manager_v1 unavailable ({err}); falling back to wl-copy/wl-paste"
                );
                Ok((Self::start_wl_cli(out_tx)?, out_rx))
            }
        }
    }

    /// Bridges the clipboard of the separate desktop `socket_name`, and only that one.
    pub fn start_separate(
        socket_name: &str,
    ) -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        let path = super::wayland_fake_input::resolve_wayland_socket_path(socket_name)
            .map_err(|e| ClipboardError::Wayland(e.to_string()))?;
        let stream = std::os::unix::net::UnixStream::connect(path)?;
        let conn = Connection::from_socket(stream)
            .map_err(|e| ClipboardError::Wayland(format!("from_socket: {e}")))?;
        let (out_tx, out_rx) = mpsc::channel::<Copied>(32);
        Ok((Self::start_ext_data_control(conn, out_tx)?, out_rx))
    }

    fn start_ext_data_control(
        conn: Connection,
        out_tx: mpsc::Sender<Copied>,
    ) -> Result<Self, ClipboardError> {
        let last_local_text = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut event_queue = conn.new_event_queue::<WaylandClipboardState>();
        let qh = event_queue.handle();
        let _registry = conn.display().get_registry(&qh, ());

        let mut state = WaylandClipboardState {
            seat: None,
            manager: None,
            device: None,
            pending_offers: HashMap::new(),
            active_offer: None,
            active_image: None,
            commands: None,
            sources: HashMap::new(),
            out_tx,
            last_local_text: Arc::clone(&last_local_text),
            announce: false,
        };

        event_queue
            .roundtrip(&mut state)
            .map_err(|e| ClipboardError::Wayland(format!("initial roundtrip: {e}")))?;

        let manager = state.manager.clone().ok_or_else(|| {
            ClipboardError::Wayland("ext_data_control_manager_v1 global not advertised".into())
        })?;
        let seat = state
            .seat
            .clone()
            .ok_or_else(|| ClipboardError::Wayland("wl_seat global not advertised".into()))?;

        let device = manager.get_data_device(&seat, &qh, ());
        state.device = Some(device);
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| ClipboardError::Wayland(format!("device roundtrip: {e}")))?;
        state.announce = true;

        let (wake_read, wake_write) = make_nonblocking_pipe()?;
        let wake_write = Arc::new(wake_write);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<ControlCmd>();
        state.commands = Some((cmd_tx.clone(), Arc::clone(&wake_write)));
        let stop_bg = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("pane-clipboard-wl".into())
            .spawn(move || {
                run_ext_data_control_loop(conn, event_queue, state, wake_read, cmd_rx, stop_bg);
            })?;

        Ok(Self {
            backend: ClipboardBackend::ExtDataControl,
            cmd_tx: Some(cmd_tx),
            wake_write: Some(wake_write),
            last_local_text,
            stop_flag,
            worker: Some(worker),
        })
    }

    fn start_wl_cli(out_tx: mpsc::Sender<Copied>) -> Result<Self, ClipboardError> {
        let last_local_text = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        // Verify wl-paste & wl-copy binaries are reachable before claiming success.
        let status = Command::new("wl-paste")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| ClipboardError::Cli(format!("wl-paste missing: {e}")))?;
        if !status.success() {
            return Err(ClipboardError::Cli("wl-paste --version failed".into()));
        }

        let stop_bg = Arc::clone(&stop_flag);
        let last_bg = Arc::clone(&last_local_text);
        let worker = thread::Builder::new()
            .name("pane-clipboard-cli".into())
            .spawn(move || {
                run_wl_paste_watch_loop(out_tx, last_bg, stop_bg);
            })?;

        Ok(Self {
            backend: ClipboardBackend::WlClipboardCli,
            cmd_tx: None,
            wake_write: None,
            last_local_text,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn backend(&self) -> ClipboardBackend {
        self.backend
    }

    /// Write UTF-8 text into the KDE Wayland clipboard (suppressing echo back
    /// to our own watcher).
    pub async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        if self.stop_flag.load(Ordering::Relaxed) {
            return Err(ClipboardError::Closed);
        }
        *self.last_local_text.lock().unwrap() = Some(text.clone());

        match self.backend {
            ClipboardBackend::ExtDataControl => {
                if let Some(tx) = &self.cmd_tx {
                    tx.send(ControlCmd::Offer(Offered::Text(text)))
                        .map_err(|_| ClipboardError::Closed)?;
                }
                self.wake_worker();
                Ok(())
            }
            ClipboardBackend::WlClipboardCli => {
                tokio::task::spawn_blocking(move || write_clipboard_cli(&text))
                    .await
                    .map_err(|e| ClipboardError::Cli(e.to_string()))?
            }
        }
    }

    /// Offers an image that is only fetched, once, when a program asks for it.
    pub fn set_image(&self, mime: String, source: ImageSource) -> Result<(), ClipboardError> {
        // Without the native protocol there is no way to wait for that.
        let Some(tx) = &self.cmd_tx else {
            return Ok(());
        };
        // The same text may be copied again afterwards.
        *self.last_local_text.lock().unwrap() = None;
        let image = RemoteImage {
            mime,
            source,
            fetched: Mutex::new(None),
        };
        tx.send(ControlCmd::Offer(Offered::Image(Arc::new(image))))
            .map_err(|_| ClipboardError::Closed)?;
        self.wake_worker();
        Ok(())
    }

    fn wake_worker(&self) {
        if let Some(fd) = &self.wake_write {
            wake(fd);
        }
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ControlCmd::Shutdown);
        }
        self.wake_worker();
    }
}

fn wake(fd: &OwnedFd) {
    let byte = [1u8];
    let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(worker) = self.worker.take() {
            // Only join quickly for the native Wayland poll loop; wl-paste --watch
            // exits once its child is reaped or when the process ends.
            if self.backend == ClipboardBackend::ExtDataControl {
                let _ = worker.join();
            }
        }
    }
}

/// Reads the current Wayland clipboard via `wl-paste`, strictly skipping any
/// selection advertising `x-kde-passwordManagerHint`.
pub fn read_clipboard_cli() -> Result<Option<String>, ClipboardError> {
    let types_out = Command::new("wl-paste")
        .arg("--list-types")
        .output()
        .map_err(|e| ClipboardError::Cli(format!("wl-paste --list-types: {e}")))?;

    if !types_out.status.success() {
        return Ok(None);
    }

    let mimes: Vec<String> = String::from_utf8_lossy(&types_out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    if should_skip_mime_types(mimes.iter().map(String::as_str)) {
        debug!("skipping clipboard entry marked with {PASSWORD_MANAGER_HINT_MIME}");
        return Ok(None);
    }

    let Some(mime) = select_best_text_mime(&mimes) else {
        return Ok(None);
    };

    let out = Command::new("wl-paste")
        .args(["--no-newline", "--type", mime])
        .output()
        .map_err(|e| ClipboardError::Cli(format!("wl-paste: {e}")))?;

    if !out.status.success() {
        return Ok(None);
    }

    let mut bytes = out.stdout;
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        bytes.truncate(MAX_CLIPBOARD_BYTES);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Writes UTF-8 text to the Wayland clipboard via `wl-copy`.
pub fn write_clipboard_cli(text: &str) -> Result<(), ClipboardError> {
    let mut child = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ClipboardError::Cli(format!("wl-copy spawn: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(ClipboardError::Cli(format!("wl-copy exited with {status}")));
    }
    Ok(())
}

fn run_wl_paste_watch_loop(
    out_tx: mpsc::Sender<Copied>,
    last_local_text: Arc<Mutex<Option<String>>>,
    stop_flag: Arc<AtomicBool>,
) {
    let Ok(mut child) = Command::new("wl-paste")
        .args(["--watch", "sh", "-c", "printf 'x\\n'"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        warn!("failed to spawn wl-paste --watch fallback");
        return;
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return;
    };

    use std::io::BufRead;
    let reader = io::BufReader::new(stdout);
    for line in reader.lines() {
        if stop_flag.load(Ordering::Relaxed) || line.is_err() {
            break;
        }
        if let Ok(Some(text)) = read_clipboard_cli() {
            let should_send = {
                let mut guard = last_local_text.lock().unwrap();
                if guard.as_deref() == Some(text.as_str()) {
                    false
                } else {
                    *guard = Some(text.clone());
                    true
                }
            };
            if should_send && out_tx.blocking_send(Copied::Text(text)).is_err() {
                break;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ============================================================================
// Native Wayland `ext_data_control_manager_v1` implementation
// ============================================================================

struct WaylandClipboardState {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    pending_offers: HashMap<ObjectId, Vec<String>>,
    active_offer: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    /// Number and format of `active_offer` if that is an image.
    active_image: Option<(u32, &'static str)>,
    /// To this very thread, for whoever reads an image later.
    commands: Option<(std::sync::mpsc::Sender<ControlCmd>, Arc<OwnedFd>)>,
    sources: HashMap<ObjectId, Offered>,
    out_tx: mpsc::Sender<Copied>,
    last_local_text: Arc<Mutex<Option<String>>>,
    /// False while the selection that existed before we connected is being reported. That one is
    /// remembered but not announced: it is old news, not something the user just copied.
    announce: bool,
}

impl WaylandClipboardState {
    fn image_copied(
        &mut self,
        offer: ext_data_control_offer_v1::ExtDataControlOfferV1,
        mime: &'static str,
    ) {
        let id = next_image_id();
        self.active_offer = Some(offer);
        self.active_image = Some((id, mime));
        // The same text may be copied again afterwards.
        *self.last_local_text.lock().unwrap() = None;
        let Some((commands, waker)) = self.commands.clone().filter(|_| self.announce) else {
            return;
        };
        let read: ImageSource = Arc::new(move || {
            let (reply, pipe) = std::sync::mpsc::channel();
            commands.send(ControlCmd::ReadImage(id, reply)).ok()?;
            wake(&waker);
            read_image(pipe.recv().ok()?)
        });
        let mime = mime.to_string();
        // Must not block here. If nobody has listened for a while, the image is no loss.
        let _ = self
            .out_tx
            .try_send(Copied::Image(CopiedImage { id, mime, read }));
    }

    fn offer(&mut self, offered: Offered, qh: &QueueHandle<Self>) {
        let (Some(manager), Some(device)) = (&self.manager, &self.device) else {
            return;
        };
        let source = manager.create_data_source(qh, ());
        match &offered {
            Offered::Text(_) => {
                for mime in PREFERRED_TEXT_MIMES {
                    source.offer((*mime).to_string());
                }
            }
            Offered::Image(image) => {
                source.offer(image.mime.clone());
                if image.mime != "image/png" {
                    source.offer("image/png".into());
                }
                source.offer(OWN_MIME.into());
            }
        }
        self.sources.insert(source.id(), offered);
        device.set_selection(Some(&source));
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandClipboardState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
                    state.seat = Some(seat);
                }
                "ext_data_control_manager_v1" if state.manager.is_none() => {
                    let mgr = registry
                        .bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        );
                    state.manager = Some(mgr);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandClipboardState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for WaylandClipboardState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WaylandClipboardState {
    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_offers.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                if let Some(prev) = state.active_offer.take() {
                    prev.destroy();
                }
                state.active_image = None;
                let Some(offer) = id else {
                    return;
                };
                let mimes = state.pending_offers.remove(&offer.id()).unwrap_or_default();
                if should_skip_mime_types(mimes.iter().map(String::as_str)) {
                    debug!(
                        "ext_data_control: skipping selection with {PASSWORD_MANAGER_HINT_MIME}"
                    );
                    offer.destroy();
                    return;
                }
                if mimes.iter().any(|m| m == OWN_MIME) {
                    offer.destroy();
                    return;
                }
                if let Some(mime) = select_image_mime(&mimes) {
                    state.image_copied(offer, mime);
                    return;
                }
                let Some(mime) = select_best_text_mime(&mimes).map(str::to_string) else {
                    offer.destroy();
                    return;
                };

                match make_blocking_pipe() {
                    Ok((read_fd, write_fd)) => {
                        offer.receive(mime, write_fd.as_fd());
                        let _ = conn.flush();
                        drop(write_fd);
                        state.active_offer = Some(offer);

                        let out_tx = state.out_tx.clone();
                        let last_local = Arc::clone(&state.last_local_text);
                        let announce = state.announce;
                        thread::spawn(move || {
                            let file = File::from(read_fd);
                            let mut buf = Vec::new();
                            let _ = file.take(MAX_CLIPBOARD_BYTES as u64).read_to_end(&mut buf);
                            if let Ok(text) = String::from_utf8(buf) {
                                let should_send = {
                                    let mut guard = last_local.lock().unwrap();
                                    if guard.as_deref() == Some(text.as_str()) {
                                        false
                                    } else {
                                        *guard = Some(text.clone());
                                        true
                                    }
                                };
                                if should_send && announce {
                                    let _ = out_tx.blocking_send(Copied::Text(text));
                                }
                            }
                        });
                    }
                    Err(err) => {
                        warn!("clipboard pipe creation failed: {err}");
                        offer.destroy();
                    }
                }
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                // We only sync the explicit clipboard selection, not middle-click primary.
                state.pending_offers.remove(&offer.id());
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                debug!("ext_data_control_device_v1 finished");
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClipboardState, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WaylandClipboardState {
    fn event(
        state: &mut Self,
        offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state
                .pending_offers
                .entry(offer.id())
                .or_default()
                .push(mime_type);
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, ()> for WaylandClipboardState {
    fn event(
        state: &mut Self,
        source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some(offered) = state.sources.get(&source.id()).cloned() {
                    // Whatever happens, `fd` gets closed, which ends the wait of the program.
                    thread::spawn(move || {
                        let mut file = File::from(fd);
                        let _ = match offered {
                            Offered::Text(text) => file.write_all(text.as_bytes()),
                            Offered::Image(_) if mime_type == OWN_MIME => Ok(()),
                            Offered::Image(image) => match image.get(&mime_type) {
                                Some(bytes) => file.write_all(&bytes),
                                None => Ok(()),
                            },
                        };
                    });
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.sources.remove(&source.id());
                source.destroy();
            }
            _ => {}
        }
    }
}

fn run_ext_data_control_loop(
    conn: Connection,
    mut event_queue: wayland_client::EventQueue<WaylandClipboardState>,
    mut state: WaylandClipboardState,
    wake_read: OwnedFd,
    cmd_rx: std::sync::mpsc::Receiver<ControlCmd>,
    stop_flag: Arc<AtomicBool>,
) {
    let qh = event_queue.handle();

    while !stop_flag.load(Ordering::Relaxed) {
        // Drain pending commands from `ClipboardBridge::set_text` / `shutdown`.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ControlCmd::Offer(offered) => state.offer(offered, &qh),
                ControlCmd::ReadImage(id, reply) => {
                    if let (Some(offer), Some((active, mime))) =
                        (&state.active_offer, state.active_image)
                        && active == id
                        && let Ok((read_fd, write_fd)) = make_blocking_pipe()
                    {
                        offer.receive(mime.into(), write_fd.as_fd());
                        let _ = reply.send(read_fd);
                    }
                }
                ControlCmd::Shutdown => {
                    stop_flag.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        if let Err(err) = event_queue.dispatch_pending(&mut state) {
            warn!("wayland clipboard dispatch_pending failed: {err}");
            break;
        }
        if let Err(err) = conn.flush() {
            warn!("wayland clipboard flush failed: {err}");
            break;
        }

        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let wl_fd = guard.connection_fd().as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                drop(guard);
                continue;
            }
            drop(guard);
            warn!("wayland clipboard poll error: {err}");
            break;
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            let mut drain = [0u8; 64];
            loop {
                let n = unsafe {
                    libc::read(
                        wake_read.as_raw_fd(),
                        drain.as_mut_ptr().cast(),
                        drain.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            if let Err(err) = guard.read() {
                warn!("wayland clipboard read failed: {err}");
                break;
            }
        } else {
            drop(guard);
        }

        if (fds[0].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strictly_skips_kde_password_manager_hint() {
        assert!(should_skip_mime_types([
            "text/plain;charset=utf-8",
            "x-kde-passwordManagerHint",
        ]));
        assert!(should_skip_mime_types(["X-KDE-PASSWORDMANAGERHINT"]));
        assert!(should_skip_mime_types([
            "text/plain",
            "application/x-kde-passwordManagerHint",
        ]));
        assert!(!should_skip_mime_types([
            "text/plain;charset=utf-8",
            "text/html",
            "UTF8_STRING",
        ]));
    }

    #[test]
    fn select_best_text_mime_blocks_secrets_and_prefers_utf8() {
        let secret = vec![
            "text/plain;charset=utf-8".to_string(),
            "x-kde-passwordManagerHint".to_string(),
        ];
        assert_eq!(select_best_text_mime(&secret), None);

        let normal = vec![
            "text/html".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(
            select_best_text_mime(&normal),
            Some("text/plain;charset=utf-8")
        );

        let image_only = vec!["image/png".to_string()];
        assert_eq!(select_best_text_mime(&image_only), None);
    }

    #[test]
    fn images_are_announced_unless_there_is_text_or_a_secret() {
        let pick = |mimes: &[&str]| {
            let mimes: Vec<_> = mimes.iter().map(|m| m.to_string()).collect();
            select_image_mime(&mimes)
        };
        assert_eq!(pick(&["image/jpeg", "image/png"]), Some("image/png"));
        assert_eq!(pick(&["text/html", "image/jpeg"]), Some("image/jpeg"));
        assert_eq!(pick(&["text/plain", "image/png"]), None);
        assert_eq!(pick(&["image/png", PASSWORD_MANAGER_HINT_MIME]), None);
        assert_eq!(pick(&["image/svg+xml"]), None);
    }

    #[test]
    fn a_photo_is_fetched_once_and_also_given_as_png() {
        let mut jpeg = io::Cursor::new(Vec::new());
        let photo = image::DynamicImage::new_rgb8(20, 10);
        photo.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg = jpeg.into_inner();
        let (copy, times) = (jpeg.clone(), Arc::new(Mutex::new(0)));
        let count = Arc::clone(&times);
        let image = RemoteImage {
            mime: "image/jpeg".into(),
            source: Arc::new(move || {
                *count.lock().unwrap() += 1;
                Some(copy.clone())
            }),
            fetched: Mutex::new(None),
        };
        assert_eq!(*image.get("image/jpeg").unwrap(), jpeg);
        assert!(image.get("image/png").unwrap().starts_with(b"\x89PNG"));
        assert_eq!(*times.lock().unwrap(), 1);
    }

    #[test]
    fn live_wayland_clipboard_connects_via_ext_data_control_and_shuts_down() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        let (bridge, _rx) = ClipboardBridge::start().expect("start clipboard bridge on Wayland");
        assert_eq!(bridge.backend(), ClipboardBackend::ExtDataControl);
        bridge.shutdown();
        drop(bridge);
    }
}
