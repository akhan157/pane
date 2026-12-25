//! The service that starts a helper for the daemon. It reads nothing from it, and only looks at who
//! it is. Windows starts it when it is needed, and it ends when nobody has needed it for a while.

use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_PIPE_CONNECTED, HANDLE,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, SecurityImpersonation,
    SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::service::{self, Access};
use crate::{registry, wire};

pub const SERVICE: PCWSTR = w!("PaneSecureDesktop");
const KEY: PCWSTR = w!(r"SOFTWARE\Pane");
/// Only administrators can write there.
const PROMPTS: PCWSTR = w!("AnswerPrompts");
const IDLE_END: Duration = Duration::from_secs(60);
/// One looks and one types, and the next pair may come before the last one is gone.
const MOST_HELPERS: usize = 4;

/// Whether an administrator allowed to answer administrator prompts from the phone.
pub fn prompts_allowed() -> bool {
    registry::read(HKEY_LOCAL_MACHINE, KEY, PROMPTS).as_deref() == Some("1")
}

/// Closed when it is not needed any more.
pub struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: whoever makes this owns the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Status(SERVICE_STATUS_HANDLE);
// SAFETY: a number that every thread may use.
unsafe impl Send for Status {}
// SAFETY: as above.
unsafe impl Sync for Status {}

static STATUS: OnceLock<Status> = OnceLock::new();
static ENDING: AtomicBool = AtomicBool::new(false);

/// Processes of helpers, as numbers so that threads may share them.
struct Helpers {
    running: Vec<usize>,
    since: Instant,
}
static HELPERS: Mutex<Option<Helpers>> = Mutex::new(None);

impl Helpers {
    /// Forgets those that have ended.
    fn tidy(&mut self) {
        self.running.retain(|process| {
            let process = HANDLE(*process as *mut _);
            // SAFETY: closed only here, right before it is forgotten.
            unsafe {
                let ended = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
                if ended {
                    let _ = CloseHandle(process);
                }
                !ended
            }
        });
        if !self.running.is_empty() {
            self.since = Instant::now();
        }
    }
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, error: u32) {
    if let Some(status) = STATUS.get() {
        let now = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            dwWin32ExitCode: error,
            ..Default::default()
        };
        // SAFETY: the handle is valid as long as the process runs.
        let _ = unsafe { SetServiceStatus(status.0, &now) };
    }
}

/// Windows ends the helpers along with the process, as they are in its job.
fn end(error: u32) -> ! {
    report(SERVICE_STOPPED, error);
    std::process::exit(error as i32)
}

unsafe extern "system" fn control(code: u32) {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN)
        && !ENDING.swap(true, Ordering::SeqCst)
    {
        report(SERVICE_STOP_PENDING, 0);
        // Windows takes it for a crash if the process is gone before this returns.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            end(0)
        });
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    // SAFETY: called by Windows for this service.
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerW(SERVICE, Some(control)) }) else {
        return;
    };
    let _ = STATUS.set(Status(handle));
    *HELPERS.lock().unwrap() = Some(Helpers {
        running: Vec::new(),
        since: Instant::now(),
    });
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            // Held while ending, so that nobody gets a helper that is about to go.
            let mut helpers = HELPERS.lock().unwrap();
            let helpers = helpers.as_mut().expect("set above");
            helpers.tidy();
            if helpers.since.elapsed() > IDLE_END {
                end(0);
            }
        }
    });
    let Err(_) = accept();
    end(1)
}

fn accept() -> Result<std::convert::Infallible> {
    let job = job()?;
    let mut pipe = pipe(true)?;
    report(SERVICE_RUNNING, 0);
    loop {
        // SAFETY: the pipe is open.
        match unsafe { ConnectNamedPipe(pipe.0, None) } {
            Err(err) if err.code() != ERROR_PIPE_CONNECTED.to_hresult() => {
                // Whoever it was is gone again.
                // SAFETY: as above.
                let _ = unsafe { DisconnectNamedPipe(pipe.0) };
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            _ => {}
        }
        let mut helpers = HELPERS.lock().unwrap();
        let helpers = helpers.as_mut().expect("set before");
        helpers.tidy();
        helpers.since = Instant::now();
        if helpers.running.len() < MOST_HELPERS
            && let Ok(client) = client(pipe.0)
            // There is always one, so that nobody else can take the name.
            && let Ok(next) = self::pipe(false)
        {
            let connected = std::mem::replace(&mut pipe, next);
            if let Ok(helper) = start_helper(&connected, &client, &job) {
                helpers.running.push(helper.0.0 as usize);
                std::mem::forget(helper);
            }
        } else {
            // SAFETY: as above.
            let _ = unsafe { DisconnectNamedPipe(pipe.0) };
        }
    }
}

fn pipe(first: bool) -> Result<Handle> {
    let access = Access::new(wire::PIPE_ACCESS)?;
    let mut mode = PIPE_ACCESS_DUPLEX;
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: the attributes outlive the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(wire::PIPE),
            mode,
            PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            MOST_HELPERS as u32 + 1,
            8192,
            8192,
            0,
            Some(&access.attributes()),
        )
    };
    if pipe.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(Handle(pipe))
}

/// Everything in it ends together with this process.
fn job() -> Result<Handle> {
    // SAFETY: the size is that of the setting.
    unsafe {
        let job = Handle(CreateJobObjectW(None, None)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )?;
        Ok(job)
    }
}

struct Client {
    process: Handle,
    session: u32,
}

fn program(process: &Handle) -> Result<PathBuf> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: the size is that of the buffer.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?;
    }
    Ok(std::ffi::OsString::from_wide(&path[..len as usize]).into())
}

/// Who is at the other end, if it is the installed daemon.
fn client(pipe: HANDLE) -> Result<Client> {
    let mut id = 0;
    let mut session = 0;
    // SAFETY: plain queries. The handle keeps the number from going to another process.
    let process = unsafe {
        GetNamedPipeClientProcessId(pipe, &mut id)?;
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE | PROCESS_SYNCHRONIZE;
        let process = Handle(OpenProcess(rights, false, id)?);
        ProcessIdToSessionId(id, &mut session)?;
        process
    };
    let own = std::env::current_exe()?.canonicalize()?;
    if program(&process)?.canonicalize()? != own {
        bail!("not the daemon");
    }
    Ok(Client { process, session })
}

/// The same handle, but one that a new process gets.
fn for_helper(handle: HANDLE) -> Result<Handle> {
    let mut out = HANDLE::default();
    // SAFETY: both belong to this process.
    unsafe {
        let own = GetCurrentProcess();
        DuplicateHandle(own, handle, own, &mut out, 0, true, DUPLICATE_SAME_ACCESS)?;
    }
    Ok(Handle(out))
}

fn start_helper(pipe: &Handle, client: &Client, job: &Handle) -> Result<Handle> {
    let (pipe, process) = (for_helper(pipe.0)?, for_helper(client.process.0)?);
    let mut desktop: Vec<u16> = r"winsta0\winlogon".encode_utf16().chain([0]).collect();
    let program = std::env::current_exe()?;
    let command = format!(
        "\"{}\" secure-hands {} {}",
        program.display(),
        pipe.0.0 as usize,
        process.0.0 as usize
    );
    let mut command: Vec<u16> = command.encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: all texts and sizes outlive the calls, all handles are closed on every way out.
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
        let own = Handle(own);
        let mut token = HANDLE::default();
        DuplicateTokenEx(
            own.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )?;
        let token = Handle(token);
        SetTokenInformation(
            token.0,
            TokenSessionId,
            std::ptr::from_ref(&client.session).cast(),
            4,
        )?;
        // It must be the system to get to that desktop, but needs none of its rights.
        let mut plain = HANDLE::default();
        CreateRestrictedToken(token.0, DISABLE_MAX_PRIVILEGE, None, None, None, &mut plain)?;
        let plain = Handle(plain);
        CreateProcessAsUserW(
            Some(plain.0),
            None,
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
            None,
            None,
            &startup,
            &mut made,
        )
        .context("start the helper")?;
        let (helper, thread) = (Handle(made.hProcess), Handle(made.hThread));
        if let Err(err) = AssignProcessToJobObject(job.0, helper.0) {
            let _ = TerminateProcess(helper.0, 1);
            return Err(err.into());
        }
        ResumeThread(thread.0);
        Ok(helper)
    }
}

/// Runs the service. Only Windows can start it.
pub fn serve() -> Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(SERVICE.0.cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context("only Windows can start this")
}

/// Sets it up, as administrator.
pub fn install(prompts: bool) -> Result<()> {
    if let Ok(running) = service::open(SERVICE, SERVICE_STOP | SERVICE_QUERY_STATUS) {
        service::stop(&running)?;
    }
    registry::write(HKEY_LOCAL_MACHINE, KEY, PROMPTS, prompts.then_some("1"))?;
    service::create(
        SERVICE,
        w!("Pane lock screen"),
        "Lets your paired devices see and unlock the lock screen of this PC. Runs only then.",
        "secure-helper",
    )
}

/// Undoes `install`.
pub fn remove() -> Result<()> {
    registry::write(HKEY_LOCAL_MACHINE, KEY, PROMPTS, None)?;
    service::delete(SERVICE)
}
