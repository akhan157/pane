//! Local Unix socket IPC bridge (`$XDG_RUNTIME_DIR/pane-im.sock`) connecting
//! `paned` (server) and `pane-im` (KWin `input-method-v1` helper client).
//!
//! Wire format: 4-byte big-endian `u32` payload length (max 1 MiB) followed by
//! a `postcard`-encoded [`ImToHost`] (client -> host) or [`HostToIm`] (host -> client)
//! message.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pane_proto::{ControlMessage, DamageRect, InputPurpose};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

pub const MAX_IM_MSG_BYTES: usize = 1024 * 1024;

/// Where `pane-im` finds `paned`. Nobody else can create files in this directory.
pub fn default_socket_path() -> PathBuf {
    runtime_dir().join("pane-im.sock")
}

/// Where the input method of the separate desktop `name` looks for `paned`.
pub fn separate_socket_path(name: &str) -> PathBuf {
    runtime_dir().join(format!("{name}-im.sock"))
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        // SAFETY: always succeeds.
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::geteuid() }).into())
}

/// Text fields and what is typed into them are only for programs of the same user.
fn ours(stream: &UnixStream) -> bool {
    // SAFETY: always succeeds.
    stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
}

#[derive(Debug, Error)]
pub enum ImBridgeError {
    #[error("socket I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("codec error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("message exceeds maximum size ({0} bytes)")]
    Oversized(usize),
    #[error("pane-im helper is not connected")]
    NotConnected,
}

/// Messages sent from `pane-im` (KWin input-method-v1 helper) to `paned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImToHost {
    Hello {
        kwin_im_active: bool,
        pid: u32,
    },
    FocusState {
        focus_generation: u32,
        editable: bool,
        purpose: InputPurpose,
        caret_rect: Option<DamageRect>,
        surrounding_text: Option<String>,
    },
    Status {
        kwin_im_active: bool,
        active_context: bool,
    },
}

impl ImToHost {
    pub fn into_control_message(&self) -> Option<ControlMessage> {
        match self {
            ImToHost::FocusState {
                focus_generation,
                editable,
                purpose,
                caret_rect,
                surrounding_text,
            } => Some(ControlMessage::FocusState {
                focus_generation: *focus_generation,
                editable: *editable,
                purpose: *purpose,
                caret_rect: *caret_rect,
                surrounding_text: surrounding_text.clone(),
            }),
            _ => None,
        }
    }
}

/// Commands sent from `paned` to `pane-im`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostToIm {
    Commit {
        seq: u64,
        focus_generation: u32,
        text: String,
    },
    Preedit {
        seq: u64,
        focus_generation: u32,
        text: String,
        cursor_byte_offset: u32,
    },
    DeleteSurrounding {
        seq: u64,
        focus_generation: u32,
        before_bytes: u32,
        after_bytes: u32,
    },
    Ping,
}

impl HostToIm {
    pub fn from_control_message(msg: &ControlMessage) -> Option<Self> {
        match msg {
            ControlMessage::ImeCommit {
                seq,
                focus_generation,
                text,
            } => Some(HostToIm::Commit {
                seq: *seq,
                focus_generation: *focus_generation,
                text: text.clone(),
            }),
            ControlMessage::ImePreedit {
                seq,
                focus_generation,
                text,
                cursor_byte_offset,
            } => Some(HostToIm::Preedit {
                seq: *seq,
                focus_generation: *focus_generation,
                text: text.clone(),
                cursor_byte_offset: *cursor_byte_offset,
            }),
            ControlMessage::ImeDeleteSurrounding {
                seq,
                focus_generation,
                before_bytes,
                after_bytes,
                ..
            } => Some(HostToIm::DeleteSurrounding {
                seq: *seq,
                focus_generation: *focus_generation,
                before_bytes: *before_bytes,
                after_bytes: *after_bytes,
            }),
            _ => None,
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), ImBridgeError> {
    let body = postcard::to_stdvec(msg)?;
    if body.len() > MAX_IM_MSG_BYTES {
        return Err(ImBridgeError::Oversized(body.len()));
    }
    let len = (body.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads the next length-prefixed frame, returning `Ok(None)` on clean EOF.
pub async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<Option<T>, ImBridgeError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(ImBridgeError::Io(err)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IM_MSG_BYTES {
        return Err(ImBridgeError::Oversized(len));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(postcard::from_bytes(&body)?))
}

/// Unix socket server hosted by `paned` to communicate with `pane-im`.
pub struct ImBridgeServer {
    socket_path: PathBuf,
    active_tx: Arc<RwLock<Option<mpsc::Sender<HostToIm>>>>,
    kwin_im_active: Arc<AtomicBool>,
    /// A text field that accepts input-method text is focused right now.
    field_focused: Arc<AtomicBool>,
    accept_task: JoinHandle<()>,
}

impl ImBridgeServer {
    pub fn bind_default() -> Result<(Self, mpsc::Receiver<ImToHost>), ImBridgeError> {
        Self::bind(default_socket_path())
    }

    pub fn bind(socket_path: PathBuf) -> Result<(Self, mpsc::Receiver<ImToHost>), ImBridgeError> {
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        info!(path = %socket_path.display(), "pane-im Unix socket server listening");

        let (event_tx, event_rx) = mpsc::channel::<ImToHost>(64);
        let active_tx: Arc<RwLock<Option<mpsc::Sender<HostToIm>>>> = Arc::new(RwLock::new(None));
        let kwin_im_active = Arc::new(AtomicBool::new(false));

        let active_tx_bg = Arc::clone(&active_tx);
        let kwin_flag_bg = Arc::clone(&kwin_im_active);
        let field_focused = Arc::new(AtomicBool::new(false));
        let focus_flag_bg = Arc::clone(&field_focused);
        let accept_task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _addr)) if !ours(&stream) => warn!("Another user wanted in"),
                    Ok((stream, _addr)) => {
                        debug!("pane-im helper connected");
                        let (mut rd, mut wr) = stream.into_split();
                        let (cmd_tx, mut cmd_rx) = mpsc::channel::<HostToIm>(64);
                        *active_tx_bg.write().await = Some(cmd_tx.clone());

                        let writer_task = tokio::spawn(async move {
                            while let Some(cmd) = cmd_rx.recv().await {
                                if let Err(err) = write_frame(&mut wr, &cmd).await {
                                    debug!("pane-im socket write ended: {err}");
                                    break;
                                }
                            }
                        });

                        let event_tx_conn = event_tx.clone();
                        let kwin_flag_conn = Arc::clone(&kwin_flag_bg);
                        let focus_flag_conn = Arc::clone(&focus_flag_bg);
                        let active_tx_conn = Arc::clone(&active_tx_bg);

                        tokio::spawn(async move {
                            while let Ok(Some(msg)) = read_frame::<_, ImToHost>(&mut rd).await {
                                match &msg {
                                    ImToHost::Hello { kwin_im_active, .. }
                                    | ImToHost::Status { kwin_im_active, .. } => {
                                        kwin_flag_conn.store(*kwin_im_active, Ordering::Relaxed);
                                    }
                                    ImToHost::FocusState { editable, .. } => {
                                        focus_flag_conn.store(*editable, Ordering::Relaxed);
                                    }
                                }
                                if event_tx_conn.send(msg).await.is_err() {
                                    break;
                                }
                            }
                            writer_task.abort();
                            // Unless a newer helper connection has already taken over.
                            let mut active = active_tx_conn.write().await;
                            if active.as_ref().is_some_and(|tx| tx.same_channel(&cmd_tx)) {
                                *active = None;
                                kwin_flag_conn.store(false, Ordering::Relaxed);
                                focus_flag_conn.store(false, Ordering::Relaxed);
                            }
                            debug!("pane-im helper disconnected");
                        });
                    }
                    Err(err) => {
                        warn!("pane-im accept error: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        });

        Ok((
            Self {
                socket_path,
                active_tx,
                kwin_im_active,
                field_focused,
                accept_task,
            },
            event_rx,
        ))
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// True while a connected `pane-im` helper has an active KWin `zwp_input_method_v1`.
    pub fn is_kwin_im_active(&self) -> bool {
        self.kwin_im_active.load(Ordering::Relaxed)
    }

    /// True when text sent to the helper will actually reach a focused text field.
    pub fn can_commit(&self) -> bool {
        self.is_kwin_im_active() && self.field_focused.load(Ordering::Relaxed)
    }

    pub async fn send(&self, cmd: HostToIm) -> Result<(), ImBridgeError> {
        let tx = self.active_tx.read().await.clone();
        match tx {
            Some(tx) => tx.send(cmd).await.map_err(|_| ImBridgeError::NotConnected),
            None => Err(ImBridgeError::NotConnected),
        }
    }

    /// Convenience helper forwarding `ControlMessage::Ime*` variants to `pane-im`.
    /// Returns `Ok(true)` if handled as an IME command, `Ok(false)` otherwise.
    pub async fn send_control_ime(&self, msg: &ControlMessage) -> Result<bool, ImBridgeError> {
        if let Some(cmd) = HostToIm::from_control_message(msg) {
            self.send(cmd).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

impl Drop for ImBridgeServer {
    fn drop(&mut self) {
        self.accept_task.abort();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Unix socket client used by `pane-im` to connect to `paned`.
pub struct ImBridgeClient {
    incoming: mpsc::Receiver<Result<HostToIm, ImBridgeError>>,
    writer: tokio::net::unix::OwnedWriteHalf,
    reader: JoinHandle<()>,
}

impl ImBridgeClient {
    pub async fn connect(socket_path: &Path) -> Result<Self, ImBridgeError> {
        let stream = UnixStream::connect(socket_path).await?;
        if !ours(&stream) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        let (mut rd, writer) = stream.into_split();
        let (tx, incoming) = mpsc::channel(64);
        // Reading in its own task makes `recv` cancel-safe. Cancelling a half-read message inside
        // `select!` would lose the message boundaries for good.
        let reader = tokio::spawn(async move {
            loop {
                let item = match read_frame(&mut rd).await {
                    Ok(Some(msg)) => Ok(msg),
                    Ok(None) => return,
                    Err(err) => Err(err),
                };
                let failed = item.is_err();
                if tx.send(item).await.is_err() || failed {
                    return;
                }
            }
        });
        Ok(Self {
            incoming,
            writer,
            reader,
        })
    }

    pub async fn send(&mut self, msg: &ImToHost) -> Result<(), ImBridgeError> {
        write_frame(&mut self.writer, msg).await
    }

    /// Next command, or `None` once the daemon has closed the connection. Cancel-safe.
    pub async fn recv(&mut self) -> Result<Option<HostToIm>, ImBridgeError> {
        self.incoming.recv().await.transpose()
    }
}

impl Drop for ImBridgeClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_sock(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pane-im-test-{tag}-{}-{nanos}.sock",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn unix_socket_roundtrip_focus_and_ime_commands() {
        let sock = unique_sock("roundtrip");
        let (server, mut rx) = ImBridgeServer::bind(sock.clone()).unwrap();
        assert!(!server.is_kwin_im_active());

        let mut client = ImBridgeClient::connect(&sock).await.unwrap();
        client
            .send(&ImToHost::Hello {
                kwin_im_active: true,
                pid: 4242,
            })
            .await
            .unwrap();

        let hello = rx.recv().await.unwrap();
        assert_eq!(
            hello,
            ImToHost::Hello {
                kwin_im_active: true,
                pid: 4242
            }
        );
        assert!(server.is_kwin_im_active());

        let focus = ImToHost::FocusState {
            focus_generation: 7,
            editable: true,
            purpose: InputPurpose::Url,
            caret_rect: Some(DamageRect {
                x: 100,
                y: 200,
                width: 2,
                height: 24,
            }),
            surrounding_text: Some("https://example.com".into()),
        };
        client.send(&focus).await.unwrap();
        let got_focus = rx.recv().await.unwrap();
        assert_eq!(got_focus, focus);
        assert_eq!(
            got_focus.into_control_message(),
            Some(ControlMessage::FocusState {
                focus_generation: 7,
                editable: true,
                purpose: InputPurpose::Url,
                caret_rect: Some(DamageRect {
                    x: 100,
                    y: 200,
                    width: 2,
                    height: 24,
                }),
                surrounding_text: Some("https://example.com".into()),
            })
        );

        let commit = ControlMessage::ImeCommit {
            seq: 99,
            focus_generation: 7,
            text: "hello 🚀".into(),
        };
        assert!(server.send_control_ime(&commit).await.unwrap());
        assert_eq!(
            client.recv().await.unwrap(),
            Some(HostToIm::Commit {
                seq: 99,
                focus_generation: 7,
                text: "hello 🚀".into(),
            })
        );

        let del = ControlMessage::ImeDeleteSurrounding {
            seq: 100,
            focus_generation: 7,
            before_bytes: 3,
            after_bytes: 0,
            before_chars: 1,
            after_chars: 0,
        };
        assert!(server.send_control_ime(&del).await.unwrap());
        assert_eq!(
            client.recv().await.unwrap(),
            Some(HostToIm::DeleteSurrounding {
                seq: 100,
                focus_generation: 7,
                before_bytes: 3,
                after_bytes: 0,
            })
        );

        drop(server);
        assert!(!sock.exists());
    }
}
