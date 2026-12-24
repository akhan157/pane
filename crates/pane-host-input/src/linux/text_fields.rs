//! Notices when a text field is focused, and types into it the way an input method does.

use std::path::PathBuf;
use std::sync::Arc;

use pane_proto::ControlMessage;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::atspi::AtSpiMonitor;
use super::im_bridge::{ImBridgeServer, ImToHost, default_socket_path, separate_socket_path};

/// Must be opened inside a tokio runtime. Ends when dropped.
pub struct TextFields {
    im: Option<Arc<ImBridgeServer>>,
    _atspi: Option<AtSpiMonitor>,
    _tasks: JoinSet<()>,
}

/// Nothing here: programs report their fields to the desktop either way.
pub struct Watching;

impl TextFields {
    /// The main desktop. `socket` is where `pane-im` connects, if not at the usual place.
    pub fn open_main(
        socket: Option<PathBuf>,
        on_focus: impl Fn(ControlMessage) + Clone + Send + 'static,
    ) -> Self {
        let mut this = Self::listen(socket.unwrap_or_else(default_socket_path), on_focus.clone());
        // Focus reports from the accessibility bus, for when pane-im is not KWin's input method.
        let (monitor, mut events) = AtSpiMonitor::spawn();
        let im = this.im.clone();
        this._tasks.spawn(async move {
            while let Some(msg) = events.recv().await {
                if !im.as_ref().is_some_and(|s| s.is_kwin_im_active()) {
                    on_focus(msg);
                }
            }
        });
        this._atspi = Some(monitor);
        this
    }

    /// The separate desktop called `name`, and only that one.
    pub fn open_separate(name: &str, on_focus: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self::listen(separate_socket_path(name), on_focus)
    }

    /// Only what connects at `socket`.
    pub fn listen(socket: PathBuf, on_focus: impl Fn(ControlMessage) + Send + 'static) -> Self {
        let mut tasks = JoinSet::new();
        let im = ImBridgeServer::bind(socket)
            .inspect_err(|err| warn!("No text-field detection through pane-im: {err}"))
            .ok()
            .map(|(server, events)| {
                tasks.spawn(forward_focus(events, on_focus));
                Arc::new(server)
            });
        Self {
            im,
            _atspi: None,
            _tasks: tasks,
        }
    }

    /// Fields are reported as long as the result is kept.
    pub fn watch(&self) -> Watching {
        Watching
    }

    /// Hands text to the focused field. False if there is none that takes it; it can still be
    /// typed as keystrokes then.
    pub async fn deliver(&self, msg: &ControlMessage) -> bool {
        match &self.im {
            Some(im) if im.can_commit() => im.send_control_ime(msg).await.unwrap_or(false),
            _ => false,
        }
    }
}

async fn forward_focus(mut events: mpsc::Receiver<ImToHost>, on_focus: impl Fn(ControlMessage)) {
    while let Some(event) = events.recv().await {
        match event {
            ImToHost::Hello {
                kwin_im_active,
                pid,
            } => info!(pid, kwin_im_active, "pane-im connected"),
            ImToHost::Status { .. } => debug!(?event, "pane-im status"),
            ImToHost::FocusState { .. } => {
                if let Some(msg) = event.into_control_message() {
                    on_focus(msg);
                }
            }
        }
    }
}
