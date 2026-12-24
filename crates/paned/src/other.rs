//! Systems Pane does not run on yet. Has the shape every system layer needs.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::desktop::Decision;

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string())
}

pub fn stop_requested() -> Result<impl Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

pub fn probe() -> Result<()> {
    bail!("this system is not supported yet")
}

pub async fn prompt(_device: &str, _code: &str, _timeout: Duration) -> Result<Decision> {
    bail!("this system is not supported yet")
}

pub fn downloads() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join("Downloads"))
}

pub async fn files_arrived(_files: &[PathBuf]) -> Result<()> {
    bail!("this system is not supported yet")
}

pub struct KeepAwake {
    pub monitors: bool,
}

impl KeepAwake {
    pub async fn start(monitors: bool) -> Self {
        Self { monitors }
    }
}
