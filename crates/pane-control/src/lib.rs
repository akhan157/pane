//! How the PC app and the terminal commands talk to `paned`.
//!
//! The daemon owns all state. Whoever connects is told the whole [`State`] at once and again after
//! every change. Messages are lines of JSON over a socket that only the same user can open.

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};

#[cfg(unix)]
#[path = "unix.rs"]
mod system;
#[cfg(windows)]
#[path = "windows.rs"]
mod system;

pub use system::{Listener, Stream, app_path, connect, daemon_path};

const MAX_LINE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Of the daemon, which keeps running the old one after an update until it is restarted.
    pub version: String,
    pub pc_name: String,
    /// Where phones on the same network find this PC.
    pub address: String,
    pub tailscale_address: Option<String>,
    /// What this PC lacks to show its screen, in words.
    pub problem: Option<String>,
    pub session: Option<Session>,
    pub asking: Option<Asking>,
    pub devices: Vec<Device>,
    pub settings: Settings,
    /// Absent without Tailscale, which carries the files.
    pub files: Option<Files>,
}

/// Files that go between this PC and other devices through Taildrop.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Files {
    /// Where files that arrive are saved.
    pub folder: String,
    /// Newest first.
    pub received: Vec<Received>,
    /// Why files cannot arrive right now, in words.
    pub problem: Option<String>,
    /// The last one, until another begins.
    pub transfer: Option<Transfer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    pub path: String,
    pub unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    pub id: u64,
    pub device: String,
    pub files: usize,
    pub sent: usize,
    /// The device is there but does not take the file. It still may.
    pub waiting: bool,
    /// Why it ended early, in words.
    pub failed: Option<String>,
}

/// A device files can be sent to right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub address: String,
}

/// Who is looking at this PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub device: String,
    pub fingerprint: String,
    /// How it is connected, in words.
    pub route: String,
    pub showing: Showing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Showing {
    Monitor,
    ExtraScreen,
    SeparateDesktop,
}

/// A device that waits to be let in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asking {
    pub device: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub fingerprint: String,
    pub last_seen_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub share_clipboard: bool,
    /// Animations, blur and the blinking caret pause while someone is connected.
    pub calm_desktop: bool,
    /// Save files that other devices send here with Taildrop.
    pub receive_files: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            share_clipboard: true,
            calm_desktop: true,
            receive_files: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Answered with [`Event::PairLink`].
    Pair {
        hours: u64,
    },
    /// `code` says which question this answers.
    Answer {
        code: String,
        allow: bool,
    },
    /// Takes away a device's access, and disconnects it.
    Remove {
        fingerprint: String,
    },
    Disconnect,
    Set(Settings),
    /// Answered with [`Event::Targets`].
    Targets,
    Send {
        target: Target,
        /// Absolute.
        paths: Vec<String>,
    },
    StopSending,
    /// Lets everyone go and ends the daemon.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    State(Box<State>),
    /// A secret: whoever has it can pair once until it expires.
    PairLink {
        uri: String,
        expires_unix: u64,
    },
    Targets {
        targets: Vec<Target>,
        /// Why there can be none, in words.
        problem: Option<String>,
    },
    Failed {
        message: String,
    },
}

/// Sent to a running app by a second one, which then ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppRequest {
    /// Go to the page that adds a device.
    pub pair: bool,
    /// Ask where these files should go.
    pub send: Vec<String>,
    /// From the launcher: without it the desktop does not let the running app come to the front.
    pub activation_token: Option<String>,
    /// End, for an update.
    pub quit: bool,
}

pub struct Receiver(BufReader<ReadHalf<Stream>>, Vec<u8>);
pub struct Sender(WriteHalf<Stream>);

pub fn split(stream: Stream) -> (Receiver, Sender) {
    let (r, w) = tokio::io::split(stream);
    (Receiver(BufReader::new(r), Vec::new()), Sender(w))
}

impl Receiver {
    /// The next message, or `None` once the other side is gone. May be cancelled. Messages this
    /// version does not know are skipped, since app and daemon can differ right after an update.
    pub async fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        loop {
            let room = MAX_LINE - self.1.len() as u64;
            let n = (&mut self.0)
                .take(room)
                .read_until(b'\n', &mut self.1)
                .await?;
            if self.1.last() == Some(&b'\n') {
                let message = serde_json::from_slice(&self.1);
                self.1.clear();
                if let Ok(message) = message {
                    return Ok(Some(message));
                }
                continue;
            }
            ensure!((self.1.len() as u64) < MAX_LINE, "message too long");
            if n == 0 {
                return Ok(None);
            }
        }
    }
}

impl Sender {
    pub async fn send<T: Serialize>(&mut self, message: &T) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        self.0.write_all(&line).await.context("send")?;
        self.0.flush().await.context("send")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_owner_and_messages_survive_unknown_ones() {
        let path = std::env::temp_dir().join(format!("pane-control-{}", std::process::id()));
        std::fs::write(&path, "left behind").unwrap();
        let listener = Listener::bind(&path).await.unwrap();
        assert!(Listener::bind(&path).await.is_err(), "in use");
        // The attempt above connected once.
        listener.accept().await.unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&path).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);

        let client = connect(&path).await.unwrap();
        let (_, mut tx) = split(client);
        let (mut rx, _keep) = split(listener.accept().await.unwrap());
        tx.send(&"from the future").await.unwrap();
        tx.send(&Request::Disconnect).await.unwrap();
        assert_eq!(rx.next().await.unwrap(), Some(Request::Disconnect));
        drop(tx);
        drop(listener);
        assert!(!path.exists());
    }

    #[test]
    fn a_long_configuration_path_still_has_a_short_socket() {
        let long = std::path::PathBuf::from("/").join("x".repeat(300));
        let path = daemon_path(Some(&long));
        assert!(path.as_os_str().len() < 100);
        assert_ne!(path, daemon_path(None));
        assert_ne!(path, daemon_path(Some(std::path::Path::new("/other"))));
    }

    #[test]
    fn missing_settings_have_defaults() {
        let state: State = serde_json::from_str(r#"{"pc_name":"a","new":1}"#).unwrap();
        assert!(state.settings.share_clipboard && state.settings.calm_desktop);
    }
}
