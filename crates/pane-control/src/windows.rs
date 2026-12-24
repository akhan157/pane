//! A named pipe that only the same user can open.

use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context as Task, Poll};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::sync::Mutex;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR};

pub enum Stream {
    Client(NamedPipeClient),
    Server(NamedPipeServer),
}

macro_rules! either {
    ($self:ident, $pipe:ident => $call:expr) => {
        match $self.get_mut() {
            Stream::Client($pipe) => $call,
            Stream::Server($pipe) => $call,
        }
    };
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Task<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        either!(self, pipe => Pin::new(pipe).poll_read(cx, buf))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Task<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        either!(self, pipe => Pin::new(pipe).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Task<'_>) -> Poll<std::io::Result<()>> {
        either!(self, pipe => Pin::new(pipe).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Task<'_>) -> Poll<std::io::Result<()>> {
        either!(self, pipe => Pin::new(pipe).poll_shutdown(cx))
    }
}

/// Frees what Windows allocated for us.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: from a function whose result has to be freed this way, and only once.
        unsafe { LocalFree(Some(HLOCAL(self.0))) };
    }
}

fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid, and `text` is freed after it was copied.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let _free = Local(text.0.cast());
        Ok(text.to_string()?)
    }
}

/// The user this process runs as, in the form `S-1-5-21-…`.
fn user() -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: the buffer is large and aligned enough for a TOKEN_USER and outlives its use.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut buffer = [0u64; 32];
        let mut len = 0;
        let size = std::mem::size_of_val(&buffer) as u32;
        let got = GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut len,
        );
        let _ = CloseHandle(token);
        got?;
        sid_text((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// One daemon or app with a configuration of its own must not be taken for the usual one.
fn pipe(name: &str, config_dir: Option<&Path>) -> PathBuf {
    let user = user().unwrap_or_default();
    let own = config_dir.map(|dir| {
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let hash = dir
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
            });
        format!("-{hash:016x}")
    });
    format!(r"\\.\pipe\{name}-{user}{}", own.unwrap_or_default()).into()
}

/// Where the daemon listens.
pub fn daemon_path(config_dir: Option<&Path>) -> PathBuf {
    pipe("pane-control", config_dir)
}

/// Where a running app listens for a second one.
pub fn app_path(config_dir: Option<&Path>) -> PathBuf {
    pipe("pane-app", config_dir)
}

/// Anyone may make a pipe of any name, so the one found has to be checked.
fn ours(pipe: &NamedPipeClient) -> Result<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open, and `owner` points into `descriptor`, which is freed last.
    unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let _free = Local(descriptor.0);
        Ok(sid_text(owner)? == user()?)
    }
}

pub async fn connect(path: &Path) -> Result<Stream> {
    let mut tries = 0;
    let pipe = loop {
        match ClientOptions::new().open(path) {
            // Between two connections, for a moment.
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && tries < 50 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            pipe => break pipe.with_context(|| format!("connect to {}", path.display()))?,
        }
    };
    if !ours(&pipe)? {
        bail!("{} belongs to another user", path.display());
    }
    Ok(Stream::Client(pipe))
}

pub struct Listener {
    /// Open for the next one to connect.
    next: Mutex<NamedPipeServer>,
    path: PathBuf,
}

impl Listener {
    /// Fails if someone listens there already.
    pub async fn bind(path: &Path) -> Result<Self> {
        let next = open(path, true).with_context(|| format!("listen on {}", path.display()))?;
        Ok(Self {
            next: Mutex::new(next),
            path: path.to_path_buf(),
        })
    }

    pub async fn accept(&self) -> Result<Stream> {
        let mut next = self.next.lock().await;
        next.connect().await?;
        let after = open(&self.path, false)?;
        Ok(Stream::Server(std::mem::replace(&mut *next, after)))
    }
}

/// Owned by and open to this user only, and never to other PCs.
fn open(path: &Path, first: bool) -> Result<NamedPipeServer> {
    let user = user()?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the descriptor outlives the call that makes the pipe with it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(format!("O:{user}D:P(A;;GA;;;{user})")),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let _free = Local(descriptor.0);
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        Ok(ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(path, (&raw mut attributes).cast())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn one_listener_many_connections() {
        let dir = std::env::temp_dir().join(format!("pane-test-{}", std::process::id()));
        let path = daemon_path(Some(&dir));
        assert_ne!(path, daemon_path(None));
        assert!(connect(&path).await.is_err(), "nobody is there");
        let listener = Listener::bind(&path).await.unwrap();
        assert!(Listener::bind(&path).await.is_err(), "taken");
        for n in 0..3u8 {
            let (server, client) = tokio::join!(listener.accept(), connect(&path));
            let (mut server, mut client) = (server.unwrap(), client.unwrap());
            client.write_all(&[n]).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), n);
            drop(server);
            assert!(client.read_u8().await.is_err(), "sees the end");
        }
    }
}
