//! Starting with Windows, and keeping the daemon running.
//!
//! There is no Windows service: those have no access to the user's screen, clipboard and sound.
//! `pane-app --serve` starts with the user's session instead and looks after a hidden daemon.

use std::fs::{File, OpenOptions};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use pane_control::{AppRequest, Request};
use slint::winit_030::winit::window::WindowAttributes;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_USERS, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE, KEY_WRITE,
    REG_LINK, REG_OPTION_OPEN_LINK, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_SZ, RegCloseKey,
    RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteValueW, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, w};

/// What starts when the user signs in.
const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const SERVICE: PCWSTR = w!("Pane service");
const APP: PCWSTR = w!("Pane");

/// The daemon needs up to 4 s to let everyone go.
const STOP: Duration = Duration::from_secs(8);
const START: Duration = Duration::from_secs(10);
/// Whatever keeps failing this soon after its start will not get better by itself.
const TOO_SOON: Duration = Duration::from_secs(20);
const MAX_LOG: u64 = 1024 * 1024;

pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

fn starts(name: PCWSTR) -> bool {
    // SAFETY: only asks whether the value is there.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    };
    result == ERROR_SUCCESS
}

/// Starts `program` with `argument` at every sign-in, or no longer.
fn set_start(name: PCWSTR, program: Option<(&Path, &str)>) -> Result<()> {
    let result = match program {
        Some((program, argument)) => {
            let line = HSTRING::from(format!("\"{}\" {argument}", program.display()));
            // With the zero at the end.
            let bytes = (line.len() as u32 + 1) * 2;
            let data = Some(line.as_ptr().cast());
            // SAFETY: the length is that of the text, which outlives the call.
            unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, RUN, name, REG_SZ.0, data, bytes) }
        }
        // SAFETY: names are constant.
        None => match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, name) } {
            ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
            other => other,
        },
    };
    result
        .ok()
        .context("Windows did not save what starts at sign-in")
}

async fn answers() -> bool {
    pane_control::connect(&pane_control::daemon_path(None))
        .await
        .is_ok()
}

/// Only asked when the daemon does not answer.
pub async fn service_running() -> bool {
    false
}

pub async fn set_service(on: bool) -> Result<()> {
    if on {
        set_start(SERVICE, Some((&std::env::current_exe()?, "--serve")))?;
        start().await
    } else {
        set_start(SERVICE, None)?;
        stop().await
    }
}

pub async fn restart_service() -> Result<()> {
    stop().await?;
    start().await
}

async fn start() -> Result<()> {
    if answers().await {
        return Ok(());
    }
    let mut keeper = std::process::Command::new(std::env::current_exe()?)
        .arg("--serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start Pane")?;
    let since = Instant::now();
    while since.elapsed() < START {
        if answers().await {
            return Ok(());
        }
        if keeper.try_wait()?.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("Pane does not start. {}", last_words())
}

async fn stop() -> Result<()> {
    let Ok(stream) = pane_control::connect(&pane_control::daemon_path(None)).await else {
        return Ok(());
    };
    let (mut rx, mut tx) = pane_control::split(stream);
    tx.send(&Request::Stop).await?;
    let gone = async { while let Ok(Some(_)) = rx.next::<pane_control::Event>().await {} };
    tokio::time::timeout(STOP, gone)
        .await
        .context("Pane does not stop.")
}

fn log_file() -> Option<PathBuf> {
    Some(config_home()?.join("pane").join("paned.log"))
}

/// The reason is in the last line.
fn last_words() -> String {
    let log = log_file().and_then(|file| std::fs::read(file).ok());
    let log = String::from_utf8_lossy(&log.unwrap_or_default()).into_owned();
    log.lines().last().unwrap_or_default().trim().to_string()
}

fn open_log() -> Result<File> {
    let file = log_file().context("no place for the log")?;
    std::fs::create_dir_all(file.parent().context("no directory")?)?;
    if file.metadata().is_ok_and(|m| m.len() > MAX_LOG) {
        std::fs::rename(&file, file.with_extension("old.log"))?;
    }
    Ok(OpenOptions::new().create(true).append(true).open(file)?)
}

/// Runs the daemon without a window until it is told to stop, and starts it again if it crashes.
pub fn serve() -> Result<()> {
    let daemon = std::env::current_exe()?.with_file_name("paned.exe");
    let mut failures = 0;
    loop {
        let since = Instant::now();
        let status = std::process::Command::new(&daemon)
            .arg("serve")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(open_log()?)
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()
            .with_context(|| format!("start {}", daemon.display()))?;
        // It may have been switched off just when it had crashed.
        if status.success() || !starts(SERVICE) {
            return Ok(());
        }
        failures = if since.elapsed() < TOO_SOON {
            failures + 1
        } else {
            1
        };
        if failures > 3 {
            bail!("the daemon keeps failing: {status}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// For the installer, which cannot replace programs that are running.
pub async fn quit() -> Result<()> {
    if let Ok(stream) = pane_control::connect(&pane_control::app_path(None)).await {
        let (mut rx, mut tx) = pane_control::split(stream);
        let request = AppRequest {
            quit: true,
            ..Default::default()
        };
        tx.send(&request).await?;
        let _ = tokio::time::timeout(STOP, rx.next::<AppRequest>()).await;
    }
    stop().await
}

/// The daemon runs again if it did before the update.
pub async fn after_install() -> Result<()> {
    if starts(SERVICE) {
        set_service(true).await?;
    }
    Ok(())
}

/// What the daemon knows of screens.
const PANE_KEY: PCWSTR = w!(r"Software\Pane");
const SIZES: PCWSTR = w!("Sizes");

/// Removes Pane's per-user registry entries from `root` without following symlinks.
fn clean_user_hive(root: HKEY) {
    // SAFETY: names are constants; `root` is a valid open registry key.
    unsafe {
        let _ = RegDeleteKeyValueW(root, RUN, APP);
        let _ = RegDeleteKeyValueW(root, RUN, SERVICE);
        let mut pane = HKEY::default();
        if RegOpenKeyExW(
            root,
            PANE_KEY,
            Some(REG_OPTION_OPEN_LINK.0),
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut pane,
        ) == ERROR_SUCCESS
        {
            let mut kind = REG_VALUE_TYPE::default();
            let is_link = RegQueryValueExW(
                pane,
                w!("SymbolicLinkValue"),
                None,
                Some(&mut kind),
                None,
                None,
            ) == ERROR_SUCCESS
                && kind == REG_LINK;
            if !is_link {
                let _ = RegDeleteValueW(pane, SIZES);
                let _ = RegCloseKey(pane);
                let _ = RegDeleteKeyW(root, PANE_KEY);
            } else {
                let _ = RegCloseKey(pane);
            }
        }
    }
}

/// Leaves nothing behind that starts at sign-in. Pairings and settings stay.
///
/// Inno Setup runs the uninstaller elevated and cannot switch back to the original user, so we
/// clean every loaded user hive under `HKEY_USERS` in addition to `HKEY_CURRENT_USER`.
pub async fn before_uninstall() -> Result<()> {
    set_start(APP, None)?;
    set_start(SERVICE, None)?;
    clean_user_hive(HKEY_CURRENT_USER);
    let mut index = 0u32;
    let mut buf = [0u16; 256];
    loop {
        let mut len = buf.len() as u32;
        // SAFETY: `buf` is valid for `len` u16 elements.
        let status = unsafe {
            RegEnumKeyExW(
                HKEY_USERS,
                index,
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        index += 1;
        if status != ERROR_SUCCESS {
            continue;
        }
        let name = String::from_utf16_lossy(&buf[..len as usize]);
        if name.eq_ignore_ascii_case(".DEFAULT") || name.to_ascii_lowercase().ends_with("_classes")
        {
            continue;
        }
        let subkey = HSTRING::from(&name);
        let mut user = HKEY::default();
        // SAFETY: `subkey` outlives the call; closed immediately after cleaning.
        if unsafe {
            RegOpenKeyExW(
                HKEY_USERS,
                &subkey,
                Some(0),
                KEY_READ | KEY_WRITE,
                &mut user,
            )
        } == ERROR_SUCCESS
        {
            clean_user_hive(user);
            // SAFETY: opened just above.
            let _ = unsafe { RegCloseKey(user) };
        }
    }
    quit().await
}

pub async fn open(path: &str) -> Result<()> {
    let file = HSTRING::from(path);
    // SAFETY: the text outlives the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &file,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // Up to 32 are errors, for historical reasons.
    if result.0 as usize <= 32 {
        bail!("{path} could not be opened.");
    }
    Ok(())
}

/// A running program cannot be replaced there; the installer has to end it.
pub fn replaced(_program: &Path) -> bool {
    false
}

pub fn become_program(mut command: std::process::Command) -> Result<()> {
    command.spawn()?;
    Ok(())
}

/// The user has just started this program, so it may let the running one come to the front.
pub fn give_way() {
    // SAFETY: a plain call.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

pub fn to_front(window: WindowAttributes, _token: String) -> WindowAttributes {
    window
}

pub async fn tray_ready() -> bool {
    true
}

pub fn autostart() -> bool {
    starts(APP)
}

pub fn set_autostart(on: bool, program: &Path) -> Result<()> {
    set_start(APP, on.then_some((program, "--tray")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::{
        REG_OPTION_NON_VOLATILE, RegCreateKeyExW, RegDeleteTreeW,
    };

    #[test]
    fn clean_user_hive_removes_only_pane_entries() {
        let subkey = HSTRING::from(format!(
            r"Software\PaneTestUninstall-{}",
            std::process::id()
        ));
        let mut root = HKEY::default();
        // SAFETY: creates a temporary test key under HKCU.
        assert_eq!(
            unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    &subkey,
                    None,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_READ | KEY_WRITE,
                    None,
                    &mut root,
                    None,
                )
            },
            ERROR_SUCCESS
        );
        let value = HSTRING::from("example");
        let bytes = (value.len() as u32 + 1) * 2;
        let data = Some(value.as_ptr().cast());
        // SAFETY: `root` is a valid temporary test key.
        unsafe {
            assert_eq!(
                RegSetKeyValueW(root, RUN, APP, REG_SZ.0, data, bytes),
                ERROR_SUCCESS
            );
            assert_eq!(
                RegSetKeyValueW(root, RUN, SERVICE, REG_SZ.0, data, bytes),
                ERROR_SUCCESS
            );
            assert_eq!(
                RegSetKeyValueW(root, RUN, w!("OtherApp"), REG_SZ.0, data, bytes),
                ERROR_SUCCESS
            );
            assert_eq!(
                RegSetKeyValueW(root, PANE_KEY, SIZES, REG_SZ.0, data, bytes),
                ERROR_SUCCESS
            );
        }

        clean_user_hive(root);

        // SAFETY: checking values in our temporary test key.
        unsafe {
            assert_eq!(
                RegGetValueW(root, RUN, APP, RRF_RT_REG_SZ, None, None, None),
                ERROR_FILE_NOT_FOUND
            );
            assert_eq!(
                RegGetValueW(root, RUN, SERVICE, RRF_RT_REG_SZ, None, None, None),
                ERROR_FILE_NOT_FOUND
            );
            assert_eq!(
                RegGetValueW(root, RUN, w!("OtherApp"), RRF_RT_REG_SZ, None, None, None),
                ERROR_SUCCESS
            );
            let mut pane = HKEY::default();
            assert_eq!(
                RegOpenKeyExW(root, PANE_KEY, Some(0), KEY_READ, &mut pane),
                ERROR_FILE_NOT_FOUND
            );
            let _ = RegCloseKey(root);
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &subkey);
        }
    }
}
