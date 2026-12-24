//! `pane-im`: KWin `input-method-v1` virtual keyboard helper daemon.
//!
//! When configured as KDE Plasma's Virtual Keyboard (occupying KWin's free
//! `input-method-v1` slot), KWin launches `pane-im` with a privileged Wayland
//! socket advertising `zwp_input_method_v1`. `pane-im` bridges focus state,
//! input purpose, surrounding text, and UTF-8 `commit_string` / `preedit` /
//! `delete_surrounding_text` commands over `$XDG_RUNTIME_DIR/pane-im.sock`
//! to `paned`.
//!
//! When launched outside KWin (where `zwp_input_method_v1` is not advertised),
//! `pane-im` falls back gracefully: it still connects to `paned`'s Unix socket,
//! reports `kwin_im_active = false` so `paned` activates AT-SPI2 / uinput
//! fallbacks, and exits cleanly on SIGINT/SIGTERM.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use pane_host_input::linux::im_bridge::{HostToIm, ImBridgeClient, ImToHost, default_socket_path};
use pane_proto::InputPurpose;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle, event_created_child};
use wayland_protocols::wp::input_method::zv1::client::{
    zwp_input_method_context_v1, zwp_input_method_v1,
};

// zwp_text_input_v1::ContentHint bit flags used by input-method-unstable-v1
pub const CONTENT_HINT_HIDDEN_TEXT: u32 = 0x40;
pub const CONTENT_HINT_SENSITIVE_DATA: u32 = 0x80;

// zwp_text_input_v1::ContentPurpose enum values
pub const CONTENT_PURPOSE_NORMAL: u32 = 0;
pub const CONTENT_PURPOSE_ALPHA: u32 = 1;
pub const CONTENT_PURPOSE_DIGITS: u32 = 2;
pub const CONTENT_PURPOSE_NUMBER: u32 = 3;
pub const CONTENT_PURPOSE_PHONE: u32 = 4;
pub const CONTENT_PURPOSE_URL: u32 = 5;
pub const CONTENT_PURPOSE_EMAIL: u32 = 6;
pub const CONTENT_PURPOSE_NAME: u32 = 7;
pub const CONTENT_PURPOSE_PASSWORD: u32 = 8;
pub const CONTENT_PURPOSE_DATE: u32 = 9;
pub const CONTENT_PURPOSE_TIME: u32 = 10;
pub const CONTENT_PURPOSE_DATETIME: u32 = 11;
pub const CONTENT_PURPOSE_TERMINAL: u32 = 12;

// zwp_text_input_v1::PreeditStyle::Underline
const PREEDIT_STYLE_UNDERLINE: u32 = 4;

/// Maps `zwp_input_method_context_v1::content_type(hint, purpose)` into
/// `pane_proto::InputPurpose`.
pub fn map_content_type(hint: u32, purpose: u32) -> InputPurpose {
    if (hint & (CONTENT_HINT_HIDDEN_TEXT | CONTENT_HINT_SENSITIVE_DATA)) != 0 {
        return InputPurpose::Password;
    }
    match purpose {
        CONTENT_PURPOSE_URL => InputPurpose::Url,
        CONTENT_PURPOSE_EMAIL => InputPurpose::Email,
        CONTENT_PURPOSE_PASSWORD => InputPurpose::Password,
        CONTENT_PURPOSE_DIGITS | CONTENT_PURPOSE_NUMBER | CONTENT_PURPOSE_PHONE => {
            InputPurpose::Number
        }
        CONTENT_PURPOSE_TERMINAL => InputPurpose::Terminal,
        _ => InputPurpose::Normal,
    }
}

/// Strips surrounding text whenever the active field is a password/sensitive
/// input so secrets are never sent over the network to the phone.
pub fn sanitize_surrounding_text(
    purpose: InputPurpose,
    surrounding: Option<String>,
) -> Option<String> {
    if purpose == InputPurpose::Password {
        None
    } else {
        surrounding
    }
}

/// Translates `DeleteSurrounding { before_bytes, after_bytes }` into the
/// `(index, length)` arguments expected by `zwp_input_method_context_v1::delete_surrounding_text`.
pub fn delete_surrounding_args(before_bytes: u32, after_bytes: u32) -> (i32, u32) {
    let before = before_bytes.min(i32::MAX as u32);
    let index = -(before as i32);
    let length = before.saturating_add(after_bytes);
    (index, length)
}

struct CliArgs {
    socket_path: PathBuf,
    check_only: bool,
}

fn parse_args() -> CliArgs {
    let mut socket_path = default_socket_path();
    let mut check_only = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                if let Some(p) = args.next() {
                    socket_path = PathBuf::from(p);
                }
            }
            "--check" => check_only = true,
            "-h" | "--help" => {
                println!(
                    "pane-im: KWin input-method-v1 bridge for Pane\n\nUsage: pane-im [--socket <path>] [--check]"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    CliArgs {
        socket_path,
        check_only,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pane_im=info,pane_host_input=info".into()),
        )
        .init();

    let cli = parse_args();

    if cli.check_only {
        match probe_kwin_input_method() {
            Ok(true) => {
                println!("OK   zwp_input_method_v1 advertised (launched by KWin Virtual Keyboard)");
                return Ok(());
            }
            Ok(false) => {
                println!(
                    "INFO zwp_input_method_v1 not advertised on this Wayland connection (normal unless launched by KWin Virtual Keyboard)"
                );
                return Ok(());
            }
            Err(err) => {
                println!("WARN Wayland connection unavailable: {err}");
                return Ok(());
            }
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let (im_event_tx, im_event_rx) = mpsc::channel::<ImToHost>(64);
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<HostToIm>();

    let (kwin_im_active, wake_write, wl_thread) =
        start_wayland_im_worker(im_event_tx.clone(), cmd_rx, Arc::clone(&stop));

    if kwin_im_active {
        info!(
            socket = %cli.socket_path.display(),
            "pane-im active with KWin zwp_input_method_v1"
        );
    } else {
        warn!(
            socket = %cli.socket_path.display(),
            "zwp_input_method_v1 unavailable (not launched by KWin Virtual Keyboard); running in graceful fallback standby"
        );
    }

    let stop_sig = Arc::clone(&stop);
    let wake_sig = wake_write.as_ref().map(|fd| fd.as_raw_fd());
    tokio::spawn(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
        info!("pane-im shutting down");
        stop_sig.store(true, Ordering::Relaxed);
        if let Some(raw_fd) = wake_sig {
            let b = [1u8];
            let _ = unsafe { libc::write(raw_fd, b.as_ptr().cast(), 1) };
        }
    });

    run_socket_bridge_loop(
        cli.socket_path,
        kwin_im_active,
        im_event_rx,
        cmd_tx,
        wake_write,
        stop,
    )
    .await;

    if let Some(handle) = wl_thread {
        let _ = handle.join();
    }
    Ok(())
}

async fn run_socket_bridge_loop(
    socket_path: PathBuf,
    kwin_im_active: bool,
    mut im_event_rx: mpsc::Receiver<ImToHost>,
    cmd_tx: std::sync::mpsc::Sender<HostToIm>,
    wake_write: Option<OwnedFd>,
    stop: Arc<AtomicBool>,
) {
    let mut last_focus: Option<ImToHost> = None;

    while !stop.load(Ordering::Relaxed) {
        let mut client = match ImBridgeClient::connect(&socket_path).await {
            Ok(c) => {
                info!(path = %socket_path.display(), "connected to paned Unix socket");
                c
            }
            Err(err) => {
                debug!(
                    path = %socket_path.display(),
                    "waiting for paned socket ({err})"
                );
                // Keep draining Wayland focus events so we send latest state once connected.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    maybe_ev = im_event_rx.recv() => {
                        if let Some(ev @ ImToHost::FocusState { .. }) = maybe_ev {
                            last_focus = Some(ev);
                        }
                    }
                }
                continue;
            }
        };

        let hello = ImToHost::Hello {
            kwin_im_active,
            pid: std::process::id(),
        };
        if let Err(err) = client.send(&hello).await {
            debug!("failed to send Hello to paned: {err}");
            continue;
        }
        if let Some(ref focus) = last_focus {
            let _ = client.send(focus).await;
        }

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                maybe_ev = im_event_rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        return;
                    };
                    if matches!(ev, ImToHost::FocusState { .. }) {
                        last_focus = Some(ev.clone());
                    }
                    if let Err(err) = client.send(&ev).await {
                        debug!("paned socket write failed: {err}");
                        break;
                    }
                }
                incoming = client.recv() => {
                    match incoming {
                        Ok(Some(HostToIm::Ping)) => {
                            let status = ImToHost::Status {
                                kwin_im_active,
                                active_context: matches!(
                                    last_focus,
                                    Some(ImToHost::FocusState { editable: true, .. })
                                ),
                            };
                            if client.send(&status).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(cmd)) => {
                            if kwin_im_active {
                                let _ = cmd_tx.send(cmd);
                                if let Some(ref fd) = wake_write {
                                    let b = [1u8];
                                    let _ = unsafe { libc::write(fd.as_raw_fd(), b.as_ptr().cast(), 1) };
                                }
                            } else {
                                debug!(?cmd, "ignoring IME command in fallback standby mode");
                            }
                        }
                        Ok(None) => {
                            info!("paned socket closed; will reconnect");
                            break;
                        }
                        Err(err) => {
                            debug!("paned socket read error: {err}");
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn make_nonblocking_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

struct ProbeState {
    has_im_v1: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event
            && interface == "zwp_input_method_v1"
        {
            state.has_im_v1 = true;
        }
    }
}

fn probe_kwin_input_method() -> Result<bool> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<ProbeState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = ProbeState { has_im_v1: false };
    queue.roundtrip(&mut state)?;
    Ok(state.has_im_v1)
}

fn start_wayland_im_worker(
    im_event_tx: mpsc::Sender<ImToHost>,
    cmd_rx: std::sync::mpsc::Receiver<HostToIm>,
    stop: Arc<AtomicBool>,
) -> (bool, Option<OwnedFd>, Option<std::thread::JoinHandle<()>>) {
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(err) => {
            warn!("Wayland connect failed: {err}");
            return (false, None, None);
        }
    };

    let mut queue = conn.new_event_queue::<WaylandImState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = WaylandImState::new(im_event_tx);
    if let Err(err) = queue.roundtrip(&mut state) {
        warn!("Wayland initial roundtrip failed: {err}");
        return (false, None, None);
    }

    if state.input_method.is_none() {
        return (false, None, None);
    }

    let Ok((wake_read, wake_write)) = make_nonblocking_pipe() else {
        return (false, None, None);
    };

    let handle = std::thread::Builder::new()
        .name("pane-im-wayland".into())
        .spawn(move || {
            run_wayland_im_loop(conn, queue, state, wake_read, cmd_rx, stop);
        })
        .ok();

    (handle.is_some(), Some(wake_write), handle)
}

struct WaylandImState {
    input_method: Option<zwp_input_method_v1::ZwpInputMethodV1>,
    context: Option<zwp_input_method_context_v1::ZwpInputMethodContextV1>,
    serial: u32,
    focus_generation: u32,
    pending_hint: u32,
    pending_purpose: u32,
    pending_surrounding: Option<String>,
    event_tx: mpsc::Sender<ImToHost>,
}

impl WaylandImState {
    fn new(event_tx: mpsc::Sender<ImToHost>) -> Self {
        Self {
            input_method: None,
            context: None,
            serial: 0,
            focus_generation: 0,
            pending_hint: 0,
            pending_purpose: CONTENT_PURPOSE_NORMAL,
            pending_surrounding: None,
            event_tx,
        }
    }

    fn emit_focus_state(&self, editable: bool) {
        let purpose = if editable {
            map_content_type(self.pending_hint, self.pending_purpose)
        } else {
            InputPurpose::Normal
        };
        let surrounding_text = if editable {
            sanitize_surrounding_text(purpose, self.pending_surrounding.clone())
        } else {
            None
        };
        let msg = ImToHost::FocusState {
            focus_generation: self.focus_generation,
            editable,
            purpose,
            caret_rect: None,
            surrounding_text,
        };
        let _ = self.event_tx.try_send(msg);
    }

    fn apply_command(&self, cmd: HostToIm) {
        let Some(ref ctx) = self.context else {
            debug!(?cmd, "dropping IME command: no active input_method_context");
            return;
        };
        match cmd {
            HostToIm::Commit {
                focus_generation,
                text,
                ..
            } => {
                if focus_generation != 0 && focus_generation != self.focus_generation {
                    debug!(
                        focus_generation,
                        current = self.focus_generation,
                        "dropping stale ImeCommit"
                    );
                    return;
                }
                ctx.commit_string(self.serial, text);
            }
            HostToIm::Preedit {
                focus_generation,
                text,
                cursor_byte_offset,
                ..
            } => {
                if focus_generation != 0 && focus_generation != self.focus_generation {
                    return;
                }
                ctx.preedit_cursor(cursor_byte_offset.min(i32::MAX as u32) as i32);
                if !text.is_empty() {
                    ctx.preedit_styling(0, text.len() as u32, PREEDIT_STYLE_UNDERLINE);
                }
                ctx.preedit_string(self.serial, text.clone(), text);
            }
            HostToIm::DeleteSurrounding {
                focus_generation,
                before_bytes,
                after_bytes,
                ..
            } => {
                if focus_generation != 0 && focus_generation != self.focus_generation {
                    return;
                }
                let (index, length) = delete_surrounding_args(before_bytes, after_bytes);
                ctx.delete_surrounding_text(index, length);
                // Per input-method-unstable-v1 spec, delete_surrounding_text is
                // applied immediately following a commit_string request.
                ctx.commit_string(self.serial, String::new());
            }
            HostToIm::Ping => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandImState {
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
            && interface == "zwp_input_method_v1"
            && state.input_method.is_none()
        {
            let im = registry.bind::<zwp_input_method_v1::ZwpInputMethodV1, _, _>(
                name,
                version.min(1),
                qh,
                (),
            );
            state.input_method = Some(im);
        }
    }
}

impl Dispatch<zwp_input_method_v1::ZwpInputMethodV1, ()> for WaylandImState {
    fn event(
        state: &mut Self,
        _: &zwp_input_method_v1::ZwpInputMethodV1,
        event: zwp_input_method_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v1::Event::Activate { id } => {
                if let Some(old) = state.context.replace(id) {
                    old.destroy();
                }
                state.focus_generation = state.focus_generation.wrapping_add(1).max(1);
                state.pending_hint = 0;
                state.pending_purpose = CONTENT_PURPOSE_NORMAL;
                state.pending_surrounding = None;
                debug!(
                    focus_generation = state.focus_generation,
                    "input_method_v1 activated"
                );
                state.emit_focus_state(true);
            }
            zwp_input_method_v1::Event::Deactivate { context } => {
                context.destroy();
                state.context = None;
                state.pending_surrounding = None;
                state.focus_generation = state.focus_generation.wrapping_add(1).max(1);
                debug!(
                    focus_generation = state.focus_generation,
                    "input_method_v1 deactivated"
                );
                state.emit_focus_state(false);
            }
            _ => {}
        }
    }

    event_created_child!(WaylandImState, zwp_input_method_v1::ZwpInputMethodV1, [
        zwp_input_method_v1::EVT_ACTIVATE_OPCODE => (zwp_input_method_context_v1::ZwpInputMethodContextV1, ()),
    ]);
}

impl Dispatch<zwp_input_method_context_v1::ZwpInputMethodContextV1, ()> for WaylandImState {
    fn event(
        state: &mut Self,
        _: &zwp_input_method_context_v1::ZwpInputMethodContextV1,
        event: zwp_input_method_context_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_context_v1::Event::SurroundingText { text, .. } => {
                state.pending_surrounding = Some(text);
            }
            zwp_input_method_context_v1::Event::ContentType { hint, purpose } => {
                state.pending_hint = hint;
                state.pending_purpose = purpose;
            }
            zwp_input_method_context_v1::Event::CommitState { serial } => {
                state.serial = serial;
                if state.context.is_some() {
                    state.emit_focus_state(true);
                }
            }
            zwp_input_method_context_v1::Event::Reset => {
                state.pending_surrounding = None;
            }
            _ => {}
        }
    }
}

fn run_wayland_im_loop(
    conn: Connection,
    mut queue: wayland_client::EventQueue<WaylandImState>,
    mut state: WaylandImState,
    wake_read: OwnedFd,
    cmd_rx: std::sync::mpsc::Receiver<HostToIm>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            state.apply_command(cmd);
        }

        if let Err(err) = queue.dispatch_pending(&mut state) {
            warn!("pane-im dispatch_pending failed: {err}");
            break;
        }
        if let Err(err) = conn.flush() {
            warn!("pane-im flush failed: {err}");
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
            drop(guard);
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            warn!("pane-im poll failed: {err}");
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
                warn!("pane-im Wayland read failed: {err}");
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
    use pane_host_input::linux::im_bridge::ImBridgeServer;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn maps_wayland_content_type_to_input_purpose() {
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_NORMAL),
            InputPurpose::Normal
        );
        assert_eq!(map_content_type(0, CONTENT_PURPOSE_URL), InputPurpose::Url);
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_EMAIL),
            InputPurpose::Email
        );
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_PASSWORD),
            InputPurpose::Password
        );
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_NUMBER),
            InputPurpose::Number
        );
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_DIGITS),
            InputPurpose::Number
        );
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_PHONE),
            InputPurpose::Number
        );
        assert_eq!(
            map_content_type(0, CONTENT_PURPOSE_TERMINAL),
            InputPurpose::Terminal
        );
        // Hidden/sensitive content hint always upgrades to Password.
        assert_eq!(
            map_content_type(CONTENT_HINT_HIDDEN_TEXT, CONTENT_PURPOSE_NORMAL),
            InputPurpose::Password
        );
        assert_eq!(
            map_content_type(CONTENT_HINT_SENSITIVE_DATA, CONTENT_PURPOSE_URL),
            InputPurpose::Password
        );
    }

    #[test]
    fn redacts_surrounding_text_for_password_fields() {
        assert_eq!(
            sanitize_surrounding_text(InputPurpose::Password, Some("supersecret".into())),
            None
        );
        assert_eq!(
            sanitize_surrounding_text(InputPurpose::Url, Some("https://kde.org".into())),
            Some("https://kde.org".into())
        );
    }

    #[test]
    fn delete_surrounding_args_computes_negative_offset_and_total_len() {
        assert_eq!(delete_surrounding_args(4, 2), (-4, 6));
        assert_eq!(delete_surrounding_args(0, 5), (0, 5));
        assert_eq!(delete_surrounding_args(1, 0), (-1, 1));
    }

    #[tokio::test]
    async fn fallback_standby_connects_and_reports_status() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sock = std::env::temp_dir().join(format!(
            "pane-im-standby-{}-{nanos}.sock",
            std::process::id()
        ));
        let (server, mut server_rx) = ImBridgeServer::bind(sock.clone()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let stop_bg = Arc::clone(&stop);

        let task = tokio::spawn(run_socket_bridge_loop(
            sock, false, ev_rx, cmd_tx, None, stop_bg,
        ));

        let hello = tokio::time::timeout(Duration::from_secs(2), server_rx.recv())
            .await
            .expect("hello timeout")
            .expect("hello message");
        assert!(matches!(
            hello,
            ImToHost::Hello {
                kwin_im_active: false,
                ..
            }
        ));
        assert!(!server.is_kwin_im_active());

        server.send(HostToIm::Ping).await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(2), server_rx.recv())
            .await
            .expect("status timeout")
            .expect("status message");
        assert_eq!(
            status,
            ImToHost::Status {
                kwin_im_active: false,
                active_context: false,
            }
        );

        stop.store(true, Ordering::Relaxed);
        task.abort();
        drop(server);
    }
}
