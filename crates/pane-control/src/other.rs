//! To become a named pipe that only the same user can open.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

pub type Stream = tokio::io::DuplexStream;

pub fn daemon_path(_config_dir: Option<&Path>) -> PathBuf {
    PathBuf::new()
}

pub fn app_path(_config_dir: Option<&Path>) -> PathBuf {
    PathBuf::new()
}

pub async fn connect(_: &Path) -> Result<Stream> {
    bail!("this system is not supported yet")
}

pub struct Listener;

impl Listener {
    pub async fn bind(_: &Path) -> Result<Self> {
        bail!("this system is not supported yet")
    }

    pub async fn accept(&self) -> Result<Stream> {
        bail!("this system is not supported yet")
    }
}
