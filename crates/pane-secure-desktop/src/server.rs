//! The service that starts a helper for the daemon. It reads nothing from it, and only looks at who
//! it is. Windows starts it when it is needed, and it ends when nobody has needed it for a while.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HANDLE, LUID, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx,
    GetTokenInformation, PSID, RevertToSelf, SID_AND_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_QUERY, TOKEN_STATISTICS, TokenPrimary,
    TokenSessionId, TokenStatistics, WinBuiltinAdministratorsSid,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::pipe::{Handle, Pipe};
use crate::service::{self, Access};
use crate::{registry, wire};

pub const SERVICE: PCWSTR = w!("PaneSecureDesktop");
const KEY: PCWSTR = w!(r"SOFTWARE\Pane");
/// Only administrators can write there.
const PROMPTS: PCWSTR = w!("AnswerPrompts");
const IDLE_END: Duration = Duration::from_secs(60);
/// The daemon says at once what it wants.
const HELLO: Duration = Duration::from_secs(2);
/// For each signed-in user, so that nobody can take the place of others. One looks and one types,
/// and the next pair may come before the last one is gone.
const MOST_EACH: usize = 4;
const MOST: usize = 64;

/// Whether an administrator allowed to answer administrator prompts from the phone.
pub fn prompts_allowed() -> bool {
    registry::read(HKEY_LOCAL_MACHINE, KEY, PROMPTS).as_deref() == Some("1")
}

struct Status(SERVICE_STATUS_HANDLE);
// SAFETY: a number that every thread may use.
unsafe impl Send for Status {}
// SAFETY: as above.
unsafe impl Sync for Status {}

static STATUS: OnceLock<Status> = OnceLock::new();
static ENDING: AtomicBool = AtomicBool::new(false);

/// The connections there are now.
struct Guests {
    /// The session of each.
    sessions: Vec<u32>,
    /// When the last one came or went.
    since: Instant,
}

fn guests() -> MutexGuard<'static, Guests> {
    static GUESTS: OnceLock<Mutex<Guests>> = OnceLock::new();
    GUESTS
        .get_or_init(|| {
            Mutex::new(Guests {
                sessions: Vec::new(),
                since: Instant::now(),
            })
        })
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl Guests {
    fn has_room(&self, session: u32) -> bool {
        let own = self.sessions.iter().filter(|s| **s == session).count();
        own < MOST_EACH && self.sessions.len() < MOST
    }
}

/// A place among them, given back on drop.
struct Place(u32);

impl Place {
    fn take(session: u32) -> Option<Self> {
        let mut guests = guests();
        if ENDING.load(Ordering::SeqCst) || !guests.has_room(session) {
            return None;
        }
        guests.sessions.push(session);
        guests.since = Instant::now();
        Some(Self(session))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut guests = guests();
        if let Some(at) = guests.sessions.iter().position(|s| *s == self.0) {
            guests.sessions.swap_remove(at);
        }
        guests.since = Instant::now();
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
    static ENDED: Mutex<()> = Mutex::new(());
    // Never given back, so that Windows is told once.
    let _once = ENDED.lock();
    report(SERVICE_STOPPED, error);
    std::process::exit(error as i32)
}

unsafe extern "system" fn control(code: u32) {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN)
        && !ENDING.swap(true, Ordering::SeqCst)
    {
        report(SERVICE_STOP_PENDING, 0);
        // Windows takes it for a crash if the process is gone before this returns.
        thread::spawn(|| {
            thread::sleep(Duration::from_millis(50));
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
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_secs(5));
            // Held while ending, so that nobody gets a helper that is about to go.
            let guests = guests();
            if guests.sessions.is_empty() && guests.since.elapsed() > IDLE_END {
                end(0);
            }
        }
    });
    let Err(_) = accept();
    end(1)
}

fn accept() -> Result<std::convert::Infallible> {
    let mut pipe = pipe(true)?;
    guests().since = Instant::now();
    report(SERVICE_RUNNING, 0);
    loop {
        let mut session = 0;
        let asked = pipe.accept().is_ok()
            // SAFETY: the pipe is open.
            && unsafe { GetNamedPipeClientSessionId(pipe.handle.0, &mut session) }.is_ok();
        if !asked {
            pipe.disconnect();
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let Some(place) = Place::take(session) else {
            // At once, as others cannot connect meanwhile.
            pipe.disconnect();
            continue;
        };
        // There is always one, so that nobody else can take the name.
        let Ok(next) = self::pipe(false) else {
            pipe.disconnect();
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        let guest = std::mem::replace(&mut pipe, next);
        // Each on its own, so that nobody has to wait for someone who says nothing.
        let _ = thread::Builder::new().spawn(move || {
            let _place = place;
            let _ = attend(&guest, session);
        });
    }
}

fn pipe(first: bool) -> Result<Pipe> {
    let access = Access::new(wire::PIPE_ACCESS)?;
    let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: the attributes outlive the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(wire::PIPE),
            mode,
            PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            8192,
            8192,
            0,
            Some(&access.attributes()),
        )
    };
    if pipe.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    Pipe::new(Handle(pipe), None)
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

/// Gives one connection a helper and stays until that has ended.
fn attend(pipe: &Pipe, session: u32) -> Result<()> {
    let mut kind = [0];
    pipe.read(&mut kind, HELLO)?;
    let mut rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    match kind[0] {
        wire::HANDS => {}
        // To hand over the picture.
        wire::EYES => rights |= PROCESS_DUP_HANDLE,
        _ => bail!("not a request"),
    }
    let daemon = daemon(pipe, session, rights)?;
    // One for each, as they are in different sessions.
    let job = job()?;
    let helper = start_helper(pipe, &daemon, kind[0], session, &job)?;
    // SAFETY: both stay open.
    unsafe {
        let first = WaitForMultipleObjects(&[helper.0, daemon.0], false, INFINITE);
        if first != WAIT_OBJECT_0 {
            // It notices by itself, and lets go of keys then.
            WaitForSingleObject(helper.0, 1000);
        }
        let _ = TerminateProcess(helper.0, 1);
        // Its place is only free once it is really gone.
        WaitForSingleObject(helper.0, 5000);
    }
    Ok(())
}

/// The file a process was started from, as the kernel names it. Never looked up again by that name:
/// whoever started it may have put something else there meanwhile, or a place on the network.
pub fn image(process: &Handle) -> Result<String> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: the size is that of the buffer.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_NATIVE,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?;
    }
    Ok(String::from_utf16(&path[..len as usize])?)
}

/// Which sign-in a token belongs to, and its session.
fn sign_in(token: &Handle) -> Result<(LUID, u32)> {
    let mut about = TOKEN_STATISTICS::default();
    let mut session = 0u32;
    let mut len = 0;
    // SAFETY: the sizes are those of the values.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenStatistics,
            Some(std::ptr::from_mut(&mut about).cast()),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        )?;
        GetTokenInformation(
            token.0,
            TokenSessionId,
            Some(std::ptr::from_mut(&mut session).cast()),
            4,
            &mut len,
        )?;
    }
    Ok((about.AuthenticationId, session))
}

/// Who opened the pipe. Kept by Windows with the connection, unlike the number of the process.
fn caller(pipe: &Pipe) -> Result<Handle> {
    let mut token = HANDLE::default();
    // SAFETY: this thread acts as the caller only for as long as it takes to ask who that is.
    unsafe {
        ImpersonateNamedPipeClient(pipe.handle.0)?;
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
        if RevertToSelf().is_err() {
            end(1);
        }
        opened?;
    }
    Ok(Handle(token))
}

/// The process at the other end, if it is the installed daemon.
fn daemon(pipe: &Pipe, session: u32, rights: PROCESS_ACCESS_RIGHTS) -> Result<Handle> {
    let mut id = 0;
    let mut token = HANDLE::default();
    // SAFETY: plain queries. The handle keeps the number from going to another process from here on.
    let (process, token) = unsafe {
        GetNamedPipeClientProcessId(pipe.handle.0, &mut id)?;
        let process = Handle(OpenProcess(rights, false, id)?);
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token)?;
        (process, Handle(token))
    };
    // The number could have gone to another process before that, even to one of another user.
    let asked = sign_in(&caller(pipe)?)?;
    if asked != sign_in(&token)? || asked.1 != session {
        bail!("not who opened the connection");
    }
    // SAFETY: a plain call.
    let own = Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            GetCurrentProcessId(),
        )?
    });
    if !image(&process)?.eq_ignore_ascii_case(&image(&own)?) {
        bail!("not the daemon");
    }
    // SAFETY: the handle is open.
    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_TIMEOUT {
        bail!("the daemon is gone");
    }
    Ok(process)
}

/// The system in the session of the user, with as little as possible of what it usually may.
fn helper_token(session: u32) -> Result<Handle> {
    let mut administrators = [0u64; 9];
    let administrators_sid = PSID(administrators.as_mut_ptr().cast());
    let mut len = size_of_val(&administrators) as u32;
    // SAFETY: all sizes are those of the values, and every handle is closed.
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
        let value = std::ptr::from_ref(&session).cast();
        SetTokenInformation(token.0, TokenSessionId, value, 4)?;
        // It must be the system to get to that desktop, but none of its privileges, and it need not
        // count as administrator.
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            Some(administrators_sid),
            &mut len,
        )?;
        let without = [SID_AND_ATTRIBUTES {
            Sid: administrators_sid,
            Attributes: 0,
        }];
        let mut plain = HANDLE::default();
        CreateRestrictedToken(
            token.0,
            DISABLE_MAX_PRIVILEGE,
            Some(&without),
            None,
            None,
            &mut plain,
        )?;
        Ok(Handle(plain))
    }
}

/// The helper gets both handles from this process by itself, as Windows does not pass handles on to
/// a process in another session.
fn start_helper(
    pipe: &Pipe,
    daemon: &Handle,
    kind: u8,
    session: u32,
    job: &Handle,
) -> Result<Handle> {
    let token = helper_token(session)?;
    let mut desktop: Vec<u16> = r"winsta0\winlogon".encode_utf16().chain([0]).collect();
    let program = std::env::current_exe()?;
    // SAFETY: a plain query.
    let own = unsafe { GetCurrentProcessId() };
    let command = format!(
        "\"{}\" secure-hands {own} {} {} {kind}",
        program.display(),
        pipe.handle.0.0 as usize,
        daemon.0.0 as usize
    );
    let mut command: Vec<u16> = command.encode_utf16().chain([0]).collect();
    // Part of the job from the first moment, so it cannot outlive this process.
    let mut list = [0u64; 32];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(list.as_mut_ptr().cast());
    let mut len = size_of::<[u64; 32]>();
    // SAFETY: there is more than enough room for one, and the job outlives the list.
    unsafe {
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut len)?;
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            Some(std::ptr::from_ref(&job.0).cast()),
            size_of::<HANDLE>(),
            None,
            None,
        )?;
    }
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        },
        lpAttributeList: list,
    };
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: all texts outlive the call, and both handles are closed on every way out.
    unsafe {
        CreateProcessAsUserW(
            Some(token.0),
            &HSTRING::from(program.as_path()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            None,
            None,
            &startup.StartupInfo,
            &mut made,
        )
        .context("start the helper")?;
        drop(Handle(made.hThread));
        Ok(Handle(made.hProcess))
    }
}

/// Runs the service. Only Windows can start it.
pub fn serve() -> Result<()> {
    // SAFETY: only changes where this process looks for code.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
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

/// Sets it up, as administrator. If the choice about prompts cannot be kept, nothing stays set up.
pub fn install(prompts: bool) -> Result<()> {
    let done = choose(prompts).and_then(|()| {
        service::create(
            SERVICE,
            w!("Pane lock screen"),
            "Lets your paired devices see and unlock the lock screen of this PC. Runs only then.",
            "secure-helper",
        )
    });
    done.or_else(|err| {
        service::delete(SERVICE)
            .with_context(|| format!("the service may still run, after another error: {err:#}"))?;
        Err(err)
    })
}

fn choose(prompts: bool) -> Result<()> {
    let value = if prompts { "1" } else { "0" };
    // First, as anyone may start the service again right after it was stopped.
    registry::write(HKEY_LOCAL_MACHINE, KEY, PROMPTS, Some(value))
        .context("keep the choice about administrator prompts")?;
    // Not being able to read it does not count as off.
    if registry::read(HKEY_LOCAL_MACHINE, KEY, PROMPTS).as_deref() != Some(value) {
        bail!("the choice about administrator prompts was not kept");
    }
    // Helpers only look at it once.
    match service::open(SERVICE, SERVICE_STOP | SERVICE_QUERY_STATUS) {
        Ok(running) => service::stop(&running),
        Err(err) if service::is_missing(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Undoes `install`.
pub fn remove() -> Result<()> {
    service::delete(SERVICE)?;
    registry::write(HKEY_LOCAL_MACHINE, KEY, PROMPTS, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_takes_the_place_of_others() {
        let mut guests = Guests {
            sessions: vec![1; MOST_EACH],
            since: Instant::now(),
        };
        assert!(!guests.has_room(1) && guests.has_room(2));
        guests.sessions.pop();
        assert!(guests.has_room(1));
        guests.sessions = (10..).take(MOST).collect();
        assert!(!guests.has_room(1));
    }

    #[test]
    fn knows_itself() {
        // SAFETY: plain queries of this process.
        let (own, token) = unsafe {
            let id = GetCurrentProcessId();
            let own = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).unwrap());
            let mut token = HANDLE::default();
            OpenProcessToken(own.0, TOKEN_QUERY, &mut token).unwrap();
            (own, Handle(token))
        };
        let image = image(&own).unwrap();
        assert!(image.starts_with(r"\Device\"), "{image}");
        assert_eq!(sign_in(&token).unwrap(), sign_in(&token).unwrap());
    }
}
