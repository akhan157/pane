//! What the daemon needs from Windows.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest,
};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSSendMessageW};
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    IDTIMEOUT, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_YESNO,
    MESSAGEBOX_RESULT,
};
use windows::core::{HSTRING, PWSTR};

use crate::desktop::Decision;

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string())
}

pub fn stop_requested() -> Result<impl Future<Output = ()>> {
    let mut closed = tokio::signal::windows::ctrl_close()?;
    let mut shutdown = tokio::signal::windows::ctrl_shutdown()?;
    let mut interrupted = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        tokio::select! {
            _ = closed.recv() => {}
            _ = shutdown.recv() => {}
            _ = interrupted.recv() => {}
        }
    })
}

pub fn probe() -> Result<()> {
    match pane_host_video::missing() {
        Some(what) => bail!("{what}"),
        None => {
            for monitor in pane_host_video::monitors() {
                println!("{}: {} x {}", monitor.name, monitor.width, monitor.height);
            }
            Ok(())
        }
    }
}

/// Asks on the desktop and waits for the answer.
pub async fn prompt(device: &str, code: &str, timeout: Duration) -> Result<Decision> {
    let text = format!(
        "“{device}” wants full access to your screen, keyboard and mouse.\n\n\
         Allow it only if it shows this code: {code}"
    );
    let answer = tokio::task::spawn_blocking(move || {
        let (title, text) = (
            HSTRING::from("Allow a new device to control this PC?"),
            text,
        );
        let text = HSTRING::from(text);
        let style = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_SYSTEMMODAL;
        let mut answer = MESSAGEBOX_RESULT::default();
        // SAFETY: lengths are in bytes and those of the texts, which outlive the call.
        unsafe {
            WTSSendMessageW(
                None,
                WTSGetActiveConsoleSessionId(),
                windows::core::PCWSTR(title.as_ptr()),
                title.len() as u32 * 2,
                windows::core::PCWSTR(text.as_ptr()),
                text.len() as u32 * 2,
                style,
                timeout.as_secs().max(1) as u32,
                &mut answer,
                true,
            )?;
        }
        anyhow::Ok(answer)
    })
    .await??;
    Ok(match answer {
        IDYES => Decision::Allowed,
        IDTIMEOUT => Decision::TimedOut,
        _ => Decision::Denied,
    })
}

pub fn downloads() -> Option<PathBuf> {
    // SAFETY: the text is freed after it was copied.
    unsafe {
        let path: PWSTR = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None).ok()?;
        let copy = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        copy.ok().map(PathBuf::from)
    }
}

/// Never called: `Files::receive` leaves them to Tailscale here.
pub async fn files_arrived(_files: &[PathBuf]) -> Result<()> {
    Ok(())
}

/// While held, the PC does not go to sleep by itself. With `monitors`, those stay on as well: a
/// sleeping monitor produces no frames to stream.
pub struct KeepAwake {
    pub monitors: bool,
    request: Option<Request>,
}

struct Request(HANDLE);

// SAFETY: the handle can be used from any thread.
unsafe impl Send for Request {}
// SAFETY: as above, and it is only used to close it.
unsafe impl Sync for Request {}

impl KeepAwake {
    pub async fn start(monitors: bool) -> Self {
        let request = keep_awake(monitors)
            .inspect_err(|err| debug!("Could not keep the PC awake: {err}"))
            .ok();
        Self { monitors, request }
    }
}

fn keep_awake(monitors: bool) -> Result<Request> {
    let mut why: Vec<u16> = "This PC is being used from a phone.\0"
        .encode_utf16()
        .collect();
    let context = REASON_CONTEXT {
        Version: 0, // POWER_REQUEST_CONTEXT_VERSION
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: PWSTR(why.as_mut_ptr()),
        },
    };
    // SAFETY: the text outlives the call, which copies it.
    unsafe {
        let request = Request(PowerCreateRequest(&context)?);
        PowerSetRequest(request.0, PowerRequestSystemRequired)?;
        if monitors {
            PowerSetRequest(request.0, PowerRequestDisplayRequired)?;
        }
        Ok(request)
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let Some(Request(handle)) = self.request.take() else {
            return;
        };
        // SAFETY: open until here.
        unsafe {
            let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
            if self.monitors {
                let _ = PowerClearRequest(handle, PowerRequestDisplayRequired);
            }
            let _ = CloseHandle(handle);
        }
    }
}
