//! State shared by all connections: who may connect, who is connected, and desktops left running.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use pane_control::{Session, Settings};
use pane_host_input::{ClipboardBridge, Copied, CopiedImage, ImageSource, TextFields};
use pane_host_video::KeptDesktop;
use pane_proto::ControlMessage;
use pane_transport::auth::ClientStore;
use pane_transport::{CLOSE_NORMAL, CLOSE_REPLACED, CLOSE_UNAUTHORIZED, clip, write_private_file};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::desktop::Approver;
use crate::files::{Files, Taildrop};
use crate::pairing::Pairing;
use crate::strangers::Strangers;

/// How long an isolated desktop outlives its last connection.
pub const DESKTOP_KEEP: Duration = Duration::from_secs(30 * 60);

struct Kept {
    desktop: KeptDesktop,
    since: Instant,
}

struct Active {
    client: [u8; 32],
    conn: quinn::Connection,
    finished: watch::Receiver<bool>,
}

/// Held by the one session that currently owns the PC. Dropped after its teardown is complete.
pub struct Ownership {
    _finished: watch::Sender<bool>,
}

pub struct Host {
    pub name: String,
    pub fingerprint: [u8; 32],
    pub clients: ClientStore,
    pub approver: Approver,
    pub pairing: Pairing,
    /// Told whenever something the app shows may have changed.
    pub changed: watch::Sender<()>,
    pub files: Arc<Files>,
    settings: Mutex<Settings>,
    settings_file: PathBuf,
    session: Mutex<Option<(usize, Session)>>,
    problem: Mutex<Option<String>>,
    /// False in tests: no capture, input or clipboard.
    pub hardware: bool,
    /// Of the main desktop, like `clipboard`.
    pub text: TextFields,
    pub clipboard: Option<ClipboardBridge>,
    /// What has the focus, once something was heard about it.
    pub focus: watch::Sender<Option<ControlMessage>>,
    pub copied: broadcast::Sender<Copied>,
    /// The last one copied on the main desktop. Outlives a session, as it does on the phone.
    pub image: Arc<Mutex<Option<CopiedImage>>>,
    /// Bounds devices that have connected but not proven they are allowed to.
    pub strangers: Strangers,
    active: tokio::sync::Mutex<Option<Active>>,
    kept: Mutex<HashMap<[u8; 32], Kept>>,
    next_epoch: AtomicU32,
    /// The app wants the daemon to end.
    pub stop: Notify,
    tasks: Vec<JoinHandle<()>>,
}

impl Host {
    pub fn start(
        pairing: Pairing,
        config_dir: &Path,
        hardware: bool,
        im_socket: Option<PathBuf>,
        taildrop: Option<Taildrop>,
    ) -> Arc<Self> {
        let (focus, _) = watch::channel(None);
        let (copied, _) = broadcast::channel(32);
        let (changed, _) = watch::channel(());
        let settings_file = config_dir.join("settings.json");
        let mut tasks = Vec::new();

        let on_focus = {
            let focus = focus.clone();
            move |msg| drop(focus.send_replace(Some(msg)))
        };
        let text = match im_socket {
            Some(socket) if !hardware => TextFields::listen(socket, on_focus),
            socket => TextFields::open_main(socket, on_focus),
        };

        let mut clipboard = None;
        let image = Arc::new(Mutex::new(None));
        if hardware {
            match ClipboardBridge::start() {
                Ok((bridge, mut events)) => {
                    let (copied, image) = (copied.clone(), Arc::clone(&image));
                    tasks.push(tokio::spawn(async move {
                        while let Some(event) = events.recv().await {
                            *image.lock().unwrap() = match &event {
                                Copied::Image(image) => Some(image.clone()),
                                Copied::Text(_) => None,
                            };
                            let _ = copied.send(event);
                        }
                    }));
                    clipboard = Some(bridge);
                }
                Err(err) => warn!("Clipboard sharing unavailable: {err}"),
            }
        }

        let settings = read_settings(&settings_file);
        let files = Files::new(
            taildrop,
            config_dir,
            changed.clone(),
            settings.receive_files,
        );
        tasks.push(tokio::spawn(Arc::clone(&files).receive()));

        let host = Arc::new(Self {
            name: pairing.name.clone(),
            fingerprint: pairing.fingerprint(),
            clients: pairing.clients.clone(),
            pairing,
            approver: Approver::new(changed.clone()),
            changed,
            files,
            settings: Mutex::new(settings),
            settings_file,
            session: Mutex::new(None),
            problem: Mutex::new(None),
            hardware,
            text,
            clipboard,
            focus,
            copied,
            image,
            strangers: Strangers::new(),
            active: tokio::sync::Mutex::new(None),
            kept: Mutex::new(HashMap::new()),
            next_epoch: AtomicU32::new(1),
            stop: Notify::new(),
            tasks,
        });

        if hardware {
            let host = Arc::clone(&host);
            tokio::task::spawn_blocking(move || host.look_for_problems());
        }
        let weak = Arc::downgrade(&host);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(host) = weak.upgrade() else { return };
                host.end_expired_desktops();
            }
        });
        host
    }

    /// What this PC lacks to show its screen, in words. As of the last look.
    pub fn problem(&self) -> Option<String> {
        self.problem.lock().unwrap().clone()
    }

    /// Blocks while it looks.
    pub fn look_for_problems(&self) -> Option<String> {
        let found = pane_host_video::missing();
        let before = std::mem::replace(&mut *self.problem.lock().unwrap(), found.clone());
        if before != found {
            match &found {
                Some(problem) => warn!("{problem}"),
                None => info!("Nothing is missing any more"),
            }
            self.changed.send_replace(());
        }
        found
    }

    pub fn next_epoch(&self) -> u32 {
        self.next_epoch.fetch_add(1, Ordering::Relaxed)
    }

    /// Makes `conn` the owner of the PC. A previous session is told it was replaced, and this
    /// waits until that session has released the screen and all held keys.
    pub async fn take_over(&self, conn: &quinn::Connection, client: [u8; 32]) -> Ownership {
        let mut active = self.active.lock().await;
        if let Some(mut prev) = active.take() {
            prev.conn
                .close(CLOSE_REPLACED.into(), b"another device connected");
            let done = tokio::time::timeout(
                Duration::from_secs(8),
                prev.finished.wait_for(|finished| *finished),
            );
            // `Err` from wait_for means the sender is gone, which also means finished.
            if done.await.is_err() {
                warn!("Previous session is slow to shut down; continuing anyway");
            }
        }
        let (tx, finished) = watch::channel(false);
        *active = Some(Active {
            client,
            conn: conn.clone(),
            finished,
        });
        Ownership { _finished: tx }
    }

    /// Gets an image the phone announced, over whichever connection it has by then.
    pub fn phone_image(self: &Arc<Self>, client: [u8; 32], id: u32) -> ImageSource {
        let (host, runtime) = (Arc::downgrade(self), tokio::runtime::Handle::current());
        Arc::new(move || {
            let host = host.upgrade()?;
            if !host.settings().share_clipboard {
                return None;
            }
            runtime.block_on(async {
                let conn = {
                    let active = host.active.lock().await;
                    active.as_ref().filter(|a| a.client == client)?.conn.clone()
                };
                clip::fetch(&conn, id)
                    .await
                    .inspect_err(|err| warn!("Image from the phone: {err:#}"))
                    .ok()
            })
        })
    }

    /// Ends the current session. The device may connect again.
    pub async fn disconnect(&self) {
        if let Some(active) = self.active.lock().await.as_ref() {
            active.conn.close(CLOSE_NORMAL.into(), b"ended on the PC");
        }
    }

    /// Takes away the access of one device, with everything it left running.
    pub async fn remove_device(&self, fingerprint: &str) -> Result<()> {
        self.clients.remove(fingerprint)?;
        self.changed.send_replace(());
        let gone = |client: &[u8; 32]| !self.clients.is_enrolled(client);
        if let Some(active) = self.active.lock().await.as_ref()
            && gone(&active.client)
        {
            active.conn.close(CLOSE_UNAUTHORIZED.into(), b"removed");
            // Its separate desktop is only handed back once the session has ended.
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                active.finished.clone().wait_for(|finished| *finished),
            )
            .await;
        }
        let desktops: Vec<Kept> = {
            let mut kept = self.kept.lock().unwrap();
            let ids: Vec<_> = kept.keys().filter(|id| gone(id)).copied().collect();
            ids.iter().filter_map(|id| kept.remove(id)).collect()
        };
        tokio::task::spawn_blocking(move || drop(desktops));
        Ok(())
    }

    pub fn settings(&self) -> Settings {
        *self.settings.lock().unwrap()
    }

    pub fn set_settings(&self, new: Settings) -> Result<()> {
        write_private_file(&self.settings_file, &serde_json::to_vec_pretty(&new)?)?;
        *self.settings.lock().unwrap() = new;
        self.files.set_receiving(new.receive_files);
        self.changed.send_replace(());
        Ok(())
    }

    /// Lets the app show the connection `id`.
    pub fn show_session(&self, id: usize, session: Session) {
        *self.session.lock().unwrap() = Some((id, session));
        self.changed.send_replace(());
    }

    /// Changes what is shown about the connection `id`, unless another one has taken over.
    pub fn update_session(&self, id: usize, change: impl FnOnce(&mut Session)) {
        if let Some((_, session)) = self.session.lock().unwrap().as_mut().filter(|s| s.0 == id) {
            change(session);
        }
        self.changed.send_replace(());
    }

    pub fn hide_session(&self, id: usize) {
        self.session.lock().unwrap().take_if(|s| s.0 == id);
        self.changed.send_replace(());
    }

    pub fn session(&self) -> Option<Session> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, s)| s.clone())
    }

    pub fn keep_desktop(&self, client: [u8; 32], desktop: KeptDesktop) {
        info!(
            desktop = desktop.name(),
            "Isolated desktop keeps running for 30 minutes"
        );
        let kept = Kept {
            desktop,
            since: Instant::now(),
        };
        let old = self.kept.lock().unwrap().insert(client, kept);
        drop(old);
    }

    pub fn take_desktop(&self, client: &[u8; 32]) -> Option<KeptDesktop> {
        self.kept.lock().unwrap().remove(client).map(|k| k.desktop)
    }

    fn end_expired_desktops(&self) {
        let expired: Vec<Kept> = {
            let mut kept = self.kept.lock().unwrap();
            let ids: Vec<_> = kept
                .iter_mut()
                .filter_map(|(id, k)| {
                    (k.since.elapsed() >= DESKTOP_KEEP || !k.desktop.is_alive()).then_some(*id)
                })
                .collect();
            ids.iter().filter_map(|id| kept.remove(id)).collect()
        };
        if !expired.is_empty() {
            info!(count = expired.len(), "Ending unused isolated desktops");
            // Waits for processes to exit.
            tokio::task::spawn_blocking(move || drop(expired));
        }
    }
}

fn read_settings(file: &Path) -> Settings {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            warn!("Settings are unreadable, using the defaults: {err}");
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
