//! The systemd user service, and starting with the desktop.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
use slint::winit_030::winit::window::{ActivationToken, WindowAttributes};
use tokio::process::Command;

const UNIT: &str = "pane.service";

fn systemctl(args: &[&str]) -> Command {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args).stdin(Stdio::null());
    command
}

async fn change(args: &[&str]) -> Result<()> {
    let output = systemctl(args).output().await.context("run systemctl")?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        bail!("The service could not be changed: {}", why.trim());
    }
    Ok(())
}

pub async fn service_running() -> bool {
    systemctl(&["is-active", "--quiet", UNIT])
        .status()
        .await
        .is_ok_and(|status| status.success())
}

pub async fn set_service(on: bool) -> Result<()> {
    change(&[if on { "enable" } else { "disable" }, "--now", UNIT]).await
}

pub async fn restart_service() -> Result<()> {
    change(&["restart", UNIT]).await
}

pub async fn open(path: &str) -> Result<()> {
    let status = Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .status()
        .await;
    if !status.is_ok_and(|status| status.success()) {
        bail!("{path} could not be opened.");
    }
    Ok(())
}

/// Whether the file this was started from is another one by now.
pub fn replaced(program: &Path) -> bool {
    std::env::current_exe().is_ok_and(|now| now != program) && program.exists()
}

/// Only returns if that fails.
pub fn become_program(mut command: std::process::Command) -> Result<()> {
    Err(command.exec()).context("start the updated app")
}

/// Lets a new window take the focus.
pub fn to_front(window: WindowAttributes, token: String) -> WindowAttributes {
    window.with_activation_token(ActivationToken::from_raw(token))
}

pub async fn tray_ready() -> bool {
    Command::new("busctl")
        .args(["--user", "status", "org.kde.StatusNotifierWatcher"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// Plasma only finds icons installed after it started once it is told to look again, and a window
/// opened before that keeps an empty place in the taskbar. Done once for every version.
pub fn announce_icon(settings: &Path) {
    let told = settings.join("icon-announced");
    let version = env!("CARGO_PKG_VERSION");
    if std::fs::read_to_string(&told).is_ok_and(|of| of == version) {
        return;
    }
    let sent = std::process::Command::new("busctl")
        .args(["--user", "emit", "/KIconLoader", "org.kde.KIconLoader"])
        .args(["iconChanged", "i", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if sent.is_ok_and(|status| status.success()) {
        let _ = std::fs::create_dir_all(settings);
        let _ = std::fs::write(told, version);
    }
}

/// Where programs of this user keep their settings.
pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))
}

fn autostart_file() -> Option<PathBuf> {
    Some(config_home()?.join("autostart/io.github.akhan157.pane.app.desktop"))
}

pub fn autostart() -> bool {
    autostart_file().is_some_and(|file| file.exists())
}

pub fn set_autostart(on: bool, program: &Path) -> Result<()> {
    let file = autostart_file().context("no home directory")?;
    if !on {
        return std::fs::remove_file(file).context("remove the autostart entry");
    }
    std::fs::create_dir_all(file.parent().context("no autostart directory")?)?;
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Pane\nExec=\"{}\" --tray\nIcon=io.github.akhan157.pane.app\n",
        program.display()
    );
    std::fs::write(file, entry).context("write the autostart entry")
}
