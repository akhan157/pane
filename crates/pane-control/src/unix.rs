use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::net::{UnixListener, UnixStream};

pub type Stream = UnixStream;

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        // SAFETY: always succeeds.
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::geteuid() }).into())
}

/// One daemon or app with a configuration of its own must not be taken for the usual one.
fn socket(name: &str, config_dir: Option<&Path>) -> PathBuf {
    let Some(dir) = config_dir else {
        return runtime_dir().join(format!("{name}.sock"));
    };
    // Socket paths are limited to about 100 bytes, so not in `dir` itself.
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let hash = dir
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
        });
    runtime_dir().join(format!("{name}-{hash:016x}.sock"))
}

/// Where the daemon listens.
pub fn daemon_path(config_dir: Option<&Path>) -> PathBuf {
    socket("pane-control", config_dir)
}

/// Where a running app listens for a second one.
pub fn app_path(config_dir: Option<&Path>) -> PathBuf {
    socket("pane-app", config_dir)
}

fn ours(stream: &UnixStream) -> bool {
    // SAFETY: always succeeds.
    stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
}

pub async fn connect(path: &Path) -> Result<Stream> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connect to {}", path.display()))?;
    if !ours(&stream) {
        bail!("{} belongs to another user", path.display());
    }
    Ok(stream)
}

pub struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Listener {
    /// Fails if someone listens there already.
    pub async fn bind(path: &Path) -> Result<Self> {
        if UnixStream::connect(path).await.is_ok() {
            bail!("{} is in use", path.display());
        }
        let _ = std::fs::remove_file(path);
        let socket =
            UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            socket,
            path: path.to_path_buf(),
        })
    }

    pub async fn accept(&self) -> Result<Stream> {
        loop {
            let (stream, _) = self.socket.accept().await?;
            if ours(&stream) {
                return Ok(stream);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
