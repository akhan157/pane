//! What the daemon needs from Windows.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetClassNameW, HCBT_ACTIVATE, HCBT_CREATEWND, HCBT_DESTROYWND, HHOOK, IDNO,
    IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_TOPMOST, MB_YESNO, MESSAGEBOX_RESULT, MessageBoxW,
    PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT, WM_COMMAND,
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

/// Only one prompt dialog may exist at a time, even while a cancelled one is closing.
static PROMPT_LOCK: Mutex<()> = Mutex::new(());

struct PromptState {
    hwnd: Option<isize>,
    cancelled: bool,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<Arc<Mutex<PromptState>>>> = const { RefCell::new(None) };
}

fn is_dialog(hwnd: HWND) -> bool {
    let mut name = [0u16; 16];
    // SAFETY: `name` is a valid writable buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut name) } as usize;
    len == 6 && String::from_utf16_lossy(&name[..len]) == "#32770"
}

fn dismiss(hwnd: HWND) {
    // SAFETY: `WM_COMMAND` with `IDNO` asks a `MB_YESNO` message box to close as "No".
    let _ = unsafe { PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(IDNO.0 as usize), LPARAM(0)) };
}

unsafe extern "system" fn cbt_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if matches!(
        code as u32,
        HCBT_CREATEWND | HCBT_ACTIVATE | HCBT_DESTROYWND
    ) {
        let hwnd = HWND(wparam.0 as *mut _);
        HOOK_STATE.with(|slot| {
            let Some(state) = slot.borrow().as_ref().cloned() else {
                return;
            };
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            match code as u32 {
                HCBT_CREATEWND | HCBT_ACTIVATE if is_dialog(hwnd) => {
                    if state.cancelled {
                        dismiss(hwnd);
                    } else if state.hwnd.is_none() {
                        state.hwnd = Some(hwnd.0 as isize);
                    }
                }
                HCBT_DESTROYWND if state.hwnd == Some(hwnd.0 as isize) => {
                    state.hwnd = None;
                }
                _ => {}
            }
        });
    }
    // SAFETY: forward per Win32 hook contract.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct PromptGuard {
    state: Arc<Mutex<PromptState>>,
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cancelled = true;
        if let Some(hwnd) = state.hwnd.take() {
            dismiss(HWND(hwnd as *mut _));
        }
    }
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        // SAFETY: installed on this thread by `show_prompt`.
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
        HOOK_STATE.with(|slot| *slot.borrow_mut() = None);
    }
}

fn show_prompt(text: &str, state: &Arc<Mutex<PromptState>>) -> Result<MESSAGEBOX_RESULT> {
    let _serial = PROMPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if state.lock().unwrap_or_else(|e| e.into_inner()).cancelled {
        return Ok(IDNO);
    }
    HOOK_STATE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(state)));
    // SAFETY: installed only for the current thread and removed by `HookGuard`.
    let hook = unsafe { SetWindowsHookExW(WH_CBT, Some(cbt_hook), None, GetCurrentThreadId()) };
    let _hook = match hook {
        Ok(hook) => HookGuard(hook),
        Err(err) => {
            HOOK_STATE.with(|slot| *slot.borrow_mut() = None);
            return Err(err.into());
        }
    };
    let title = HSTRING::from("Allow a new device to control this PC?");
    let text = HSTRING::from(text);
    let style = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST;
    // SAFETY: strings outlive the call; hook clears `hwnd` before destruction.
    let answer = unsafe { MessageBoxW(None, &text, &title, style) };
    state.lock().unwrap_or_else(|e| e.into_inner()).hwnd = None;
    if answer.0 == 0 {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(answer)
}

/// Asks on the desktop and waits for the answer. Closes the dialog if cancelled or timed out.
pub async fn prompt(device: &str, code: &str, timeout: Duration) -> Result<Decision> {
    let text = format!(
        "“{device}” wants full access to your screen, keyboard and mouse.\n\n\
         Allow it only if it shows this code: {code}"
    );
    let state = Arc::new(Mutex::new(PromptState {
        hwnd: None,
        cancelled: false,
    }));
    let _guard = PromptGuard {
        state: Arc::clone(&state),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("pane-prompt".into())
        .spawn(move || {
            let _ = tx.send(show_prompt(&text, &state));
        })?;
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(IDYES))) => Ok(Decision::Allowed),
        Ok(Ok(Ok(_))) => Ok(Decision::Denied),
        Ok(Ok(Err(err))) => Err(err),
        Ok(Err(_)) => bail!("the prompt ended without an answer"),
        Err(_) => Ok(Decision::TimedOut),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_cancelled_prompt_skips_dialog() {
        let state = Arc::new(Mutex::new(PromptState {
            hwnd: None,
            cancelled: true,
        }));
        assert_eq!(show_prompt("unused", &state).unwrap(), IDNO);
    }

    #[tokio::test]
    async fn timed_out_prompt_dismisses_and_releases_lock() {
        let result = prompt("Test Phone", "123 456", Duration::from_millis(200)).await;
        if let Ok(decision) = result {
            assert_eq!(decision, Decision::TimedOut);
        }
        // If the dialog were still stuck open, its thread would still hold PROMPT_LOCK.
        let acquired = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(|| {
                let _guard = PROMPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            }),
        )
        .await;
        assert!(acquired.is_ok(), "prompt dialog did not close on timeout");
    }
}
