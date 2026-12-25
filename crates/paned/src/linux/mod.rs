//! What the daemon needs from the owner's KDE session besides picture, sound and input: the "allow
//! this phone?" prompt, and keeping the PC awake.

mod probe;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::signal::unix::{SignalKind, signal};
use tracing::debug;
use zbus::zvariant::Value;

use crate::desktop::Decision;

pub use probe::run_live_probe as probe;

pub fn host_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Linux PC".to_string())
}

/// Completes when the service manager or the terminal asks the daemon to stop.
pub fn stop_requested() -> Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    })
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications",
    gen_blocking = false
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.ScreenSaver",
    default_service = "org.freedesktop.ScreenSaver",
    default_path = "/org/freedesktop/ScreenSaver",
    gen_blocking = false
)]
trait ScreenSaver {
    fn inhibit(&self, application_name: &str, reason: &str) -> zbus::Result<u32>;
}

#[zbus::proxy(
    interface = "org.freedesktop.PowerManagement.Inhibit",
    default_service = "org.freedesktop.PowerManagement",
    default_path = "/org/freedesktop/PowerManagement/Inhibit",
    gen_blocking = false
)]
trait PowerManagement {
    fn inhibit(&self, application: &str, reason: &str) -> zbus::Result<u32>;
}

/// Closes the notification however the wait ends, including the phone giving up. Not one that is
/// closed already: the desktop keeps those in its history, and closing it again removes it there.
struct OpenNotification {
    proxy: NotificationsProxy<'static>,
    id: u32,
    closed: bool,
}

impl Drop for OpenNotification {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        let (proxy, id) = (self.proxy.clone(), self.id);
        tokio::spawn(async move {
            let _ = proxy.close_notification(id).await;
        });
    }
}

/// Shows a notification and waits until one of its `actions` (key and label in turn) is chosen, or
/// it is closed. `body` is markup.
async fn notify(
    bus: &zbus::Connection,
    icon: &str,
    title: &str,
    body: &str,
    actions: &[&str],
    urgent: bool,
) -> Result<Option<String>> {
    let proxy = NotificationsProxy::new(bus).await?;
    let mut chosen = proxy.receive_action_invoked().await?;
    let mut closed = proxy.receive_notification_closed().await?;
    let mut hints = HashMap::from([("desktop-entry", Value::from("io.github.akhan157.pane.host"))]);
    if urgent {
        hints.insert("urgency", Value::U8(2));
    }
    let expire = if urgent { 0 } else { -1 };
    let id = proxy
        .notify("Pane", 0, icon, title, body, actions, hints, expire)
        .await
        .context("show a notification")?;
    let mut open = OpenNotification {
        proxy: proxy.clone(),
        id,
        closed: false,
    };
    loop {
        tokio::select! {
            Some(sig) = chosen.next() => {
                if let Ok(args) = sig.args() && args.id == id {
                    return Ok(Some(args.action_key));
                }
            }
            Some(sig) = closed.next() => {
                if let Ok(args) = sig.args() && args.id == id {
                    open.closed = true;
                    return Ok(None);
                }
            }
            else => anyhow::bail!("the desktop went away"),
        }
    }
}

/// Names come from other devices; notification bodies are rendered as markup.
fn escape(name: &str) -> String {
    name.replace('&', "&amp;").replace('<', "&lt;")
}

/// Asks on the desktop and waits for the answer.
pub async fn prompt(device: &str, code: &str, timeout: Duration) -> Result<Decision> {
    let device = escape(device);
    let body = format!(
        "“{device}” wants full access to your screen, keyboard and mouse.<br/>\
         Allow it only if it shows this code: <b>{code}</b>"
    );
    let bus = zbus::Connection::session().await?;
    let asked = notify(
        &bus,
        "smartphone",
        "Allow a new device to control this PC?",
        &body,
        &["allow", "Allow", "deny", "Deny"],
        true,
    );
    match tokio::time::timeout(timeout, asked).await {
        Ok(answer) => Ok(match answer?.as_deref() {
            Some("allow") => Decision::Allowed,
            _ => Decision::Denied,
        }),
        Err(_) => Ok(Decision::TimedOut),
    }
}

pub fn downloads() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    // Answers with the home directory if nothing is set.
    let set = std::process::Command::new("xdg-user-dir")
        .arg("DOWNLOAD")
        .output()
        .ok()
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        .filter(|dir| dir.is_absolute() && *dir != home);
    Some(set.unwrap_or_else(|| home.join("Downloads")))
}

/// Tells on the desktop what has arrived, and opens it if asked to.
pub async fn files_arrived(files: &[PathBuf]) -> Result<()> {
    let name = |file: &PathBuf| {
        let name = file.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    let folder = files.first().and_then(|file| file.parent());
    let folder = folder.context("no file")?.to_path_buf();
    let place = escape(&name(&folder));
    let (title, body, mut actions) = match files {
        [file] => (
            "A file has arrived".to_string(),
            format!("{}<br/>Saved in {place}.", escape(&name(file))),
            vec!["default", "Open", "open", "Open"],
        ),
        _ => (
            format!("{} files have arrived", files.len()),
            format!("Saved in {place}."),
            vec!["default", "Show in folder"],
        ),
    };
    actions.extend(["folder", "Show in folder"]);
    let bus = zbus::Connection::session().await?;
    let chosen = notify(&bus, "document-save", &title, &body, &actions, false).await?;
    let open = match (chosen.as_deref(), files) {
        (Some("default" | "open"), [file]) => file,
        (Some(_), _) => &folder,
        (None, _) => return Ok(()),
    };
    tokio::process::Command::new("xdg-open")
        .arg(open)
        .stdin(Stdio::null())
        .status()
        .await
        .context("open it")?;
    Ok(())
}

/// While held, the PC does not go to sleep by itself. With `monitors`, those stay on as well: a
/// sleeping monitor produces no frames to stream.
pub struct KeepAwake {
    pub monitors: bool,
    _bus: Option<zbus::Connection>,
}

impl KeepAwake {
    pub async fn start(monitors: bool) -> Self {
        if monitors {
            let wake = tokio::process::Command::new("kscreen-doctor")
                .args(["--dpms", "on"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status();
            if tokio::time::timeout(Duration::from_secs(2), wake)
                .await
                .is_err()
            {
                debug!("kscreen-doctor did not answer in time");
            }
        }
        // The inhibition lasts as long as this connection does, so it cannot leak.
        let bus = async {
            let bus = zbus::connection::Builder::session()?.build().await?;
            let why = "Desktop is being viewed remotely";
            if monitors {
                ScreenSaverProxy::new(&bus)
                    .await?
                    .inhibit("Pane", why)
                    .await?;
            } else {
                PowerManagementProxy::new(&bus)
                    .await?
                    .inhibit("Pane", why)
                    .await?;
            }
            zbus::Result::Ok(bus)
        };
        Self {
            monitors,
            _bus: bus
                .await
                .inspect_err(|err| debug!("Could not keep the PC awake: {err}"))
                .ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use zbus::object_server::SignalEmitter;

    const PATH: &str = "/org/freedesktop/Notifications";

    /// A desktop that only writes down which notifications it is told to close.
    struct Desktop(mpsc::UnboundedSender<Option<u32>>);

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Desktop {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            _app: &str,
            _replaces: u32,
            _icon: &str,
            _title: &str,
            _body: &str,
            _actions: Vec<String>,
            _hints: HashMap<String, Value<'_>>,
            _expire: i32,
        ) -> u32 {
            let _ = self.0.send(None);
            7
        }
        fn close_notification(&self, id: u32) {
            let _ = self.0.send(Some(id));
        }
        #[zbus(signal)]
        async fn notification_closed(
            emitter: &SignalEmitter<'_>,
            id: u32,
            reason: u32,
        ) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn only_open_notifications_are_closed() {
        let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
        let (tx, mut calls) = mpsc::unbounded_channel();
        let guid = zbus::Guid::generate();
        let desktop = zbus::connection::Builder::unix_stream(theirs)
            .server(guid)
            .unwrap()
            .p2p()
            .serve_at(PATH, Desktop(tx))
            .unwrap()
            .build();
        let bus = zbus::connection::Builder::unix_stream(ours).p2p().build();
        let (desktop, bus) = tokio::try_join!(desktop, bus).unwrap();
        let wait = Duration::from_secs(5);

        // Missed by the owner: it has to stay in the desktop's history.
        let show = {
            let bus = bus.clone();
            tokio::spawn(async move { notify(&bus, "", "", "", &[], false).await })
        };
        let shown = tokio::time::timeout(wait, calls.recv()).await.unwrap();
        assert_eq!(shown, Some(None));
        let emitter = SignalEmitter::new(&desktop, PATH).unwrap();
        Desktop::notification_closed(&emitter, 7, 1).await.unwrap();
        let answer = tokio::time::timeout(wait, show).await.unwrap().unwrap();
        assert_eq!(answer.unwrap(), None);
        let more = tokio::time::timeout(Duration::from_millis(300), calls.recv()).await;
        assert!(more.is_err(), "closed again: {more:?}");

        // Nobody waits for the answer any more: it has to go.
        let show = tokio::spawn(async move { notify(&bus, "", "", "", &[], true).await });
        let shown = tokio::time::timeout(wait, calls.recv()).await.unwrap();
        assert_eq!(shown, Some(None));
        // Until the answer to "notify" has arrived.
        tokio::time::sleep(Duration::from_millis(100)).await;
        show.abort();
        let closed = tokio::time::timeout(wait, calls.recv()).await.unwrap();
        assert_eq!(closed, Some(Some(7)));
    }
}
