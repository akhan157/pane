//! What a system has to provide before the app can manage the service there.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use slint::winit_030::winit::window::WindowAttributes;

pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

pub async fn service_running() -> bool {
    false
}

pub async fn set_service(_on: bool) -> Result<()> {
    bail!("this system is not supported yet")
}

pub async fn restart_service() -> Result<()> {
    bail!("this system is not supported yet")
}

pub async fn open(_path: &str) -> Result<()> {
    bail!("this system is not supported yet")
}

/// A running program cannot be replaced there; the installer has to end it.
pub fn replaced(_program: &Path) -> bool {
    false
}

pub fn become_program(mut command: std::process::Command) -> Result<()> {
    command.spawn()?;
    Ok(())
}

pub fn to_front(window: WindowAttributes, _token: String) -> WindowAttributes {
    window
}

pub async fn tray_ready() -> bool {
    true
}

pub fn autostart() -> bool {
    false
}

pub fn set_autostart(_on: bool, _program: &Path) -> Result<()> {
    bail!("this system is not supported yet")
}
