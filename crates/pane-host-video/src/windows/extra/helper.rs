//! The service that plugs in the monitor, and how it gets onto the PC.
//!
//! It runs as the system, so it does as little as possible: it reads a few numbers from whoever
//! sits at this PC, and holds one monitor until they are gone. Windows starts it when it is needed, and it
//! ends when nobody has needed it for a while.
//!
//! The driver is the Virtual Display Driver by MikeTheTech. Its own ways of adding monitors restart
//! it and are open to everyone, so Pane uses none of them: the monitor is a software device, which
//! Windows removes together with the process that made it.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW,
    CM_Get_DevNode_Status, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CONFIGRET, CR_SUCCESS, DN_STARTED,
    GUID_DEVCLASS_DISPLAY, SP_COPY_STYLE, SPOST_PATH, SetupCopyOEMInfW,
};
use windows::Win32::Devices::Enumeration::Pnp::{
    HSWDEVICE, SW_DEVICE_CREATE_INFO, SWDeviceCapabilitiesDriverRequired,
    SWDeviceCapabilitiesRemovable, SWDeviceCapabilitiesSilentInstall, SwDeviceClose,
    SwDeviceCreate,
};
use windows::Win32::Devices::Properties::DEVPKEY_Device_HardwareIds;
use windows::Win32::Foundation::{
    CRYPT_E_EXISTS, CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, ERROR_SERVICE_NOT_ACTIVE, HANDLE, HLOCAL,
    LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_OPEN_STORE_FLAGS, CERT_QUERY_ENCODING_TYPE, CERT_STORE_ADD_NEW,
    CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_LOCAL_MACHINE_ID, CERT_SYSTEM_STORE_LOCATION_SHIFT,
    CertAddEncodedCertificateToStore, CertCloseStore, CertDeleteCertificateFromStore,
    CertOpenStore, HCERTSTORE, X509_ASN_ENCODING,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS, PIPE_WAIT,
};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, INFINITE, WaitForSingleObject,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, PWSTR, w};

use super::registry;
use super::request::Request;

pub const PIPE: &str = r"\\.\pipe\pane-screen";
const SERVICE: PCWSTR = w!("PaneScreen");
/// The system may do everything, administrators and whoever sits at this PC may ask.
const PIPE_ACCESS: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;IU)");
/// The system and administrators as usual, whoever sits at this PC may start it and see if it runs.
const SERVICE_ACCESS: PCWSTR =
    w!("D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;LCRP;;;IU)");
const IDLE_END: Duration = Duration::from_secs(60);
/// Time a client gets to send its request line or read a reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Time to let a client read an error reply before disconnecting.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Longer than any valid request.
const MAX_REQUEST: usize = 128;

const DEVICE: &str = r"SWD\Pane\PaneScreen";
const DRIVER_KEY: PCWSTR = w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver");
/// The folder with the driver's settings.
const DRIVER_PATH: PCWSTR = w!("VDDPATH");
const OWN_KEY: PCWSTR = w!(r"SOFTWARE\Pane");
/// The name under which Windows keeps the driver, if Pane brought it.
const OWN_DRIVER: PCWSTR = w!("ScreenDriver");
/// The driver's settings folder of another program, while Pane uses its own.
const OTHERS_PATH: PCWSTR = w!("OthersDriverPath");

/// Next to the program, where only administrators can write.
fn folder() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("screen"))
}

// ---- The monitor ----

/// Points the driver to Pane's settings. What was there is kept in the registry, so that not even a
/// crash loses it.
fn use_own_path(folder: &Path) -> Result<()> {
    let own = folder.to_string_lossy();
    if let Some(others) = registry::read(HKEY_LOCAL_MACHINE, DRIVER_KEY, DRIVER_PATH)
        && others != own
    {
        registry::write(HKEY_LOCAL_MACHINE, OWN_KEY, OTHERS_PATH, Some(&others))?;
    }
    registry::write(HKEY_LOCAL_MACHINE, DRIVER_KEY, DRIVER_PATH, Some(&own))
}

fn restore_path() {
    let now = registry::read(HKEY_LOCAL_MACHINE, DRIVER_KEY, DRIVER_PATH);
    if folder().is_ok_and(|own| now.is_some_and(|now| Path::new(&now) == own)) {
        let others = registry::read(HKEY_LOCAL_MACHINE, OWN_KEY, OTHERS_PATH);
        let _ = registry::write(
            HKEY_LOCAL_MACHINE,
            DRIVER_KEY,
            DRIVER_PATH,
            others.as_deref(),
        );
    }
    let _ = registry::write(HKEY_LOCAL_MACHINE, OWN_KEY, OTHERS_PATH, None);
}

/// Whether another program has a monitor from the same driver. All of them share one process and one
/// set of settings, so a second one would change the first.
fn driver_in_use() -> bool {
    let class = HSTRING::from(format!("{{{:?}}}", GUID_DEVCLASS_DISPLAY));
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0;
    // SAFETY: the sizes are those of the buffers.
    let ids = unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut len, &class, flags) != CR_SUCCESS {
            return false;
        }
        let mut ids = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(&class, &mut ids, flags) != CR_SUCCESS {
            return false;
        }
        ids
    };
    ids.split(|c| *c == 0)
        .filter(|id| !id.is_empty())
        .filter(|id| !String::from_utf16_lossy(id).eq_ignore_ascii_case(DEVICE))
        .any(|id| uses_driver(id).unwrap_or(false))
}

fn uses_driver(id: &[u16]) -> Option<bool> {
    let id: Vec<u16> = id.iter().copied().chain([0]).collect();
    let mut node = 0;
    let (mut status, mut problem) = (Default::default(), Default::default());
    let mut kind = Default::default();
    let mut names = [0u16; 512];
    let mut size = size_of_val(&names) as u32;
    // SAFETY: the sizes are those of the buffers.
    unsafe {
        let ok = |code: CONFIGRET| (code == CR_SUCCESS).then_some(());
        ok(CM_Locate_DevNodeW(
            &mut node,
            PCWSTR(id.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        ))?;
        ok(CM_Get_DevNode_Status(&mut status, &mut problem, node, 0))?;
        ok(CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_HardwareIds,
            &mut kind,
            Some(names.as_mut_ptr().cast()),
            &mut size,
            0,
        ))?;
    }
    let names = String::from_utf16_lossy(&names[..size as usize / 2]).to_lowercase();
    Some(status.contains(DN_STARTED) && names.contains("mttvdd"))
}

struct Monitor(HSWDEVICE);

type Made = mpsc::Sender<HRESULT>;

unsafe extern "system" fn made(_: HSWDEVICE, result: HRESULT, context: *const c_void, _: PCWSTR) {
    // SAFETY: the sender given to `SwDeviceCreate`, which outlives the device.
    let _ = unsafe { &*context.cast::<Made>() }.send(result);
}

impl Monitor {
    fn plug_in(request: &Request) -> Result<Self> {
        if driver_in_use() {
            bail!("another program uses the Virtual Display Driver");
        }
        let folder = folder()?;
        std::fs::write(folder.join("vdd_settings.xml"), request.settings())?;
        std::fs::write(folder.join("user_edid.bin"), request.edid())?;
        use_own_path(&folder)?;

        let info = SW_DEVICE_CREATE_INFO {
            cbSize: size_of::<SW_DEVICE_CREATE_INFO>() as u32,
            pszInstanceId: w!("PaneScreen"),
            // A list, which ends with an empty text.
            pszzHardwareIds: w!("MttVDD\0"),
            pszDeviceDescription: w!("Pane extra screen"),
            CapabilityFlags: (SWDeviceCapabilitiesRemovable.0
                | SWDeviceCapabilitiesSilentInstall.0
                | SWDeviceCapabilitiesDriverRequired.0) as u32,
            ..Default::default()
        };
        let (tell, told) = mpsc::channel();
        // The callback may come late, so this one is never freed.
        let tell: &'static Made = Box::leak(Box::new(tell));
        // SAFETY: all texts are constants.
        let device = unsafe {
            SwDeviceCreate(
                w!("Pane"),
                w!(r"HTREE\ROOT\0"),
                &info,
                None,
                Some(made),
                Some(std::ptr::from_ref(tell).cast()),
            )
        };
        let monitor = device.map(Self).inspect_err(|_| restore_path())?;
        told.recv_timeout(Duration::from_secs(5))
            .context("Windows does not answer")?
            .ok()?;
        Ok(monitor)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // SAFETY: made by `plug_in` and closed once.
        unsafe { SwDeviceClose(self.0) };
        restore_path();
    }
}

// ---- The service ----

struct Status(SERVICE_STATUS_HANDLE);
// SAFETY: a number that every thread may use.
unsafe impl Send for Status {}
// SAFETY: as above.
unsafe impl Sync for Status {}

static STATUS: OnceLock<Status> = OnceLock::new();
/// Since when nobody has had a screen.
static IDLE: Mutex<Option<Instant>> = Mutex::new(None);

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

/// Windows removes the monitor along with the process.
fn end(error: u32) -> ! {
    restore_path();
    report(SERVICE_STOPPED, error);
    std::process::exit(error as i32)
}

unsafe extern "system" fn control(code: u32) {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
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
    *IDLE.lock().unwrap() = Some(Instant::now());
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            // Held while ending, so that nobody gets a screen that is about to go.
            let idle = IDLE.lock().unwrap();
            if idle.is_some_and(|since| since.elapsed() > IDLE_END) {
                end(0);
            }
        }
    });
    // In case it was ended while someone had a screen.
    restore_path();
    // One pipe handle lives as long as the service does, so nobody can take the name between clients.
    let Ok(pipe) = pipe() else { end(1) };
    report(SERVICE_RUNNING, 0);
    loop {
        if !connect_client(pipe) {
            continue;
        }
        *IDLE.lock().unwrap() = None;
        answer(pipe);
        // SAFETY: `pipe` is our persistent server handle.
        let _ = unsafe { DisconnectNamedPipe(pipe) };
        *IDLE.lock().unwrap() = Some(Instant::now());
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self> {
        // SAFETY: manual-reset, initially nonsignaled, unnamed event.
        Ok(Self(unsafe { CreateEventW(None, true, false, None)? }))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: created by `Event::new` and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Waits for a pending overlapped operation, cancelling it before returning on timeout so the
/// caller's stack buffers are never touched after return.
fn wait_overlapped(
    pipe: HANDLE,
    overlapped: &mut OVERLAPPED,
    timeout: Option<Duration>,
) -> Result<u32> {
    let ms = timeout.map_or(INFINITE, |d| d.as_millis().min(u32::MAX as u128 - 1) as u32);
    // SAFETY: `overlapped.hEvent` is a valid event owned by the caller.
    let waited = unsafe { WaitForSingleObject(overlapped.hEvent, ms) };
    let mut transferred = 0;
    if waited == WAIT_OBJECT_0 {
        // SAFETY: the operation completed; `pipe` and `overlapped` are valid.
        unsafe { GetOverlappedResult(pipe, overlapped, &mut transferred, false)? };
        Ok(transferred)
    } else {
        // SAFETY: cancel and wait for the kernel to finish touching `overlapped` and its buffer.
        unsafe {
            let _ = CancelIoEx(pipe, Some(overlapped));
            let _ = GetOverlappedResult(pipe, overlapped, &mut transferred, true);
        }
        bail!("timed out")
    }
}

fn connect_client(pipe: HANDLE) -> bool {
    let Ok(event) = Event::new() else {
        return false;
    };
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // SAFETY: `pipe` is an overlapped named pipe and `overlapped` stays alive until completion.
    match unsafe { ConnectNamedPipe(pipe, Some(&mut overlapped)) } {
        Ok(()) => true,
        Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            wait_overlapped(pipe, &mut overlapped, None).is_ok()
        }
        Err(_) => false,
    }
}

fn read_some(pipe: HANDLE, buf: &mut [u8], timeout: Option<Duration>) -> Result<usize> {
    let event = Event::new()?;
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // SAFETY: `buf` and `overlapped` stay alive until `GetOverlappedResult` completes.
    match unsafe { ReadFile(pipe, Some(buf), None, Some(&mut overlapped)) } {
        Ok(()) => {
            let mut n = 0;
            // SAFETY: synchronous completion; read byte count from overlapped result.
            unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false)? };
            Ok(n as usize)
        }
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            Ok(wait_overlapped(pipe, &mut overlapped, timeout)? as usize)
        }
        Err(err) => Err(err.into()),
    }
}

fn read_line(pipe: HANDLE, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; MAX_REQUEST];
    let mut len = 0;
    while len < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out");
        }
        let n = read_some(pipe, &mut buf[len..], Some(left))?;
        if n == 0 {
            break;
        }
        len += n;
        if buf[..len].contains(&b'\n') {
            break;
        }
    }
    if len == buf.len() && !buf.contains(&b'\n') {
        bail!("request too long");
    }
    Ok(String::from_utf8(buf[..len].to_vec())?)
}

fn write_line(pipe: HANDLE, line: &str, timeout: Duration) -> Result<()> {
    let data = format!("{line}\n");
    let bytes = data.as_bytes();
    let deadline = Instant::now() + timeout;
    let mut sent = 0;
    while sent < bytes.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out");
        }
        let event = Event::new()?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        // SAFETY: `bytes` and `overlapped` stay alive until `GetOverlappedResult` completes.
        let n = match unsafe { WriteFile(pipe, Some(&bytes[sent..]), None, Some(&mut overlapped)) }
        {
            Ok(()) => {
                let mut n = 0;
                // SAFETY: synchronous completion; read byte count from overlapped result.
                unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false)? };
                n as usize
            }
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                wait_overlapped(pipe, &mut overlapped, Some(left))? as usize
            }
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            bail!("pipe closed");
        }
        sent += n;
    }
    Ok(())
}

/// Serves one client until it is gone.
fn answer(pipe: HANDLE) {
    let Ok(line) = read_line(pipe, REQUEST_TIMEOUT) else {
        return;
    };
    let Ok(request) = line.parse::<Request>() else {
        if write_line(pipe, "that is not a screen size", REQUEST_TIMEOUT).is_ok() {
            // Let the client read the error before the pipe is disconnected.
            let _ = read_some(pipe, &mut [0], Some(DRAIN_TIMEOUT));
        }
        return;
    };
    let monitor = match Monitor::plug_in(&request) {
        Ok(monitor) => monitor,
        Err(err) => {
            let text = format!("{err:#}").replace(['\r', '\n'], " ");
            if write_line(pipe, &text, REQUEST_TIMEOUT).is_ok() {
                let _ = read_some(pipe, &mut [0], Some(DRAIN_TIMEOUT));
            }
            return;
        }
    };
    if write_line(pipe, "ok", REQUEST_TIMEOUT).is_ok() {
        // Nothing more is said. This returns when the client closes the pipe or ends.
        let _ = read_some(pipe, &mut [0], None);
    }
    drop(monitor);
}

struct Access(PSECURITY_DESCRIPTOR);

impl Access {
    fn new(text: PCWSTR) -> Result<Self> {
        let mut made = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a constant text. Freed on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text,
                SDDL_REVISION_1,
                &mut made,
                None,
            )?;
        }
        Ok(Self(made))
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn pipe() -> Result<HANDLE> {
    pipe_at(PIPE)
}

fn pipe_at(name: &str) -> Result<HANDLE> {
    let access = Access::new(PIPE_ACCESS)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: access.0.0,
        bInheritHandle: false.into(),
    };
    // Nobody else may have taken the name, and overlapped I/O lets stalled requests time out.
    let mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED;
    // SAFETY: the attributes outlive the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(name),
            mode,
            PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            256,
            256,
            0,
            Some(&attributes),
        )
    };
    if pipe.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(pipe)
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

// ---- Asking for the service ----

struct Service(SC_HANDLE);

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: opened by the functions below.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Service> {
    // SAFETY: a plain call.
    Ok(Service(unsafe { OpenSCManagerW(None, None, access)? }))
}

fn service(access: u32) -> Result<Service> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    // SAFETY: the manager is open.
    Ok(Service(unsafe {
        OpenServiceW(manager.0, SERVICE, access)?
    }))
}

/// Whether this PC can have extra screens.
pub fn installed() -> bool {
    service(SERVICE_QUERY_STATUS).is_ok() && !driver_in_use()
}

pub fn start() -> Result<()> {
    let service = service(SERVICE_START)?;
    // SAFETY: the service is open.
    match unsafe { StartServiceW(service.0, None) } {
        Err(err) if err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Err(err.into()),
        _ => Ok(()),
    }
}

// ---- Setting it up, as administrator ----

fn stop(service: &Service) -> Result<()> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the service is open.
    unsafe {
        match ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) {
            Err(err) if err.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
            other => other?,
        }
        for _ in 0..100 {
            QueryServiceStatus(service.0, &mut status)?;
            if status.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    bail!("the service for extra screens does not stop")
}

/// Trusts the maker of the driver for as long as this exists, unless this PC already did.
struct Trust {
    store: HCERTSTORE,
    added: Option<*const CERT_CONTEXT>,
}

impl Trust {
    fn new(certificate: &[u8]) -> Result<Self> {
        let flags = CERT_SYSTEM_STORE_LOCAL_MACHINE_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT;
        // SAFETY: the name is a constant.
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(0),
                None,
                CERT_OPEN_STORE_FLAGS(flags),
                Some(w!("TrustedPublisher").0.cast()),
            )?
        };
        let mut trust = Self { store, added: None };
        let mut added = std::ptr::null_mut();
        // SAFETY: the store is open.
        let result = unsafe {
            CertAddEncodedCertificateToStore(
                Some(store),
                X509_ASN_ENCODING,
                certificate,
                CERT_STORE_ADD_NEW,
                Some(&mut added),
            )
        };
        match result {
            Ok(()) => trust.added = Some(added),
            Err(err) if err.code() == CRYPT_E_EXISTS => {}
            Err(err) => return Err(err).context("trust the maker of the driver"),
        }
        Ok(trust)
    }
}

impl Drop for Trust {
    fn drop(&mut self) {
        // SAFETY: both come from `new`. Deleting also frees the certificate.
        unsafe {
            if let Some(added) = self.added {
                let _ = CertDeleteCertificateFromStore(added);
            }
            let _ = CertCloseStore(Some(self.store), 0);
        }
    }
}

/// Gives the driver to Windows. Returns the name it has there.
fn add_driver(folder: &Path) -> Result<String> {
    let certificate = std::fs::read(folder.join("publisher.cer")).context("read publisher.cer")?;
    let _trust = Trust::new(&certificate)?;
    let inf: Vec<u16> = folder
        .join("MttVDD.inf")
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let mut kept = [0u16; 260];
    let mut name = PWSTR::null();
    // SAFETY: `name` points into `kept`, which outlives it.
    unsafe {
        SetupCopyOEMInfW(
            PCWSTR(inf.as_ptr()),
            None,
            SPOST_PATH,
            SP_COPY_STYLE(0),
            Some(&mut kept),
            None,
            Some(&mut name),
        )
        .context("add the driver")?;
        Ok(name.to_string()?)
    }
}

fn pnputil(args: &[&str]) -> bool {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    Command::new(Path::new(&system).join(r"System32\pnputil.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .is_ok_and(|out| out.status.success())
}

fn forget_driver(name: &str) {
    // Windows refuses while someone else's device needs it.
    pnputil(&["/delete-driver", name]);
}

/// Makes extra screens possible on this PC. The driver is expected in `screen` next to the program.
pub fn install() -> Result<()> {
    let folder = folder()?;
    if let Ok(service) = service(SERVICE_STOP | SERVICE_QUERY_STATUS) {
        stop(&service)?;
    }
    let before = registry::read(HKEY_LOCAL_MACHINE, OWN_KEY, OWN_DRIVER);
    let had = drivers();
    let driver = add_driver(&folder)?;
    if !had.contains(&driver.to_lowercase()) {
        registry::write(HKEY_LOCAL_MACHINE, OWN_KEY, OWN_DRIVER, Some(&driver))?;
        if let Some(before) = before.filter(|b| *b != driver) {
            pnputil(&["/remove-device", DEVICE]);
            forget_driver(&before);
        }
    }

    let command = HSTRING::from(format!(
        "\"{}\" screen-helper",
        std::env::current_exe()?.display()
    ));
    let title = w!("Pane extra screen");
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    // SAFETY: all texts outlive the calls.
    unsafe {
        let made = CreateServiceW(
            manager.0,
            SERVICE,
            title,
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            &command,
            None,
            None,
            None,
            None,
            None,
        );
        let service = match made {
            Ok(made) => Service(made),
            Err(err) if err.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                let service = service(SERVICE_ALL_ACCESS)?;
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_DEMAND_START,
                    SERVICE_ERROR_NORMAL,
                    &command,
                    None,
                    None,
                    None,
                    None,
                    None,
                    title,
                )?;
                service
            }
            Err(err) => return Err(err).context("add the service"),
        };
        let about = HSTRING::from(
            "Adds a screen in the shape of your phone while it is connected with Pane. Runs only then.",
        );
        let about = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(about.as_ptr().cast_mut()),
        };
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some(std::ptr::from_ref(&about).cast()),
        )?;
        let access = Access::new(SERVICE_ACCESS)?;
        SetServiceObjectSecurity(service.0, DACL_SECURITY_INFORMATION, access.0)?;
    }
    Ok(())
}

/// Names of all drivers Windows keeps that did not come with it.
fn drivers() -> Vec<String> {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let Ok(files) = std::fs::read_dir(Path::new(&system).join("INF")) else {
        return Vec::new();
    };
    files
        .flatten()
        .map(|f| f.file_name().to_string_lossy().to_lowercase())
        .filter(|n| n.starts_with("oem") && n.ends_with(".inf"))
        .collect()
}

/// Undoes `install`. Goes on when a step fails.
pub fn remove() -> Result<()> {
    if let Ok(service) = service(SERVICE_ALL_ACCESS) {
        let _ = stop(&service);
        // SAFETY: the service is open.
        unsafe { DeleteService(service.0) }.context("remove the service")?;
    }
    pnputil(&["/remove-device", DEVICE]);
    if let Some(driver) = registry::read(HKEY_LOCAL_MACHINE, OWN_KEY, OWN_DRIVER) {
        forget_driver(&driver);
        registry::write(HKEY_LOCAL_MACHINE, OWN_KEY, OWN_DRIVER, None)?;
    }
    restore_path();
    let folder = folder()?;
    for file in ["vdd_settings.xml", "user_edid.bin"] {
        let _ = std::fs::remove_file(folder.join(file));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicU32, Ordering};

    fn test_pipe_name() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        format!(
            r"\\.\pipe\pane-screen-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: owned test pipe handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    #[test]
    fn persistent_pipe_blocks_second_instance_and_reuses_handle() {
        let name = test_pipe_name();
        let pipe = OwnedHandle(pipe_at(&name).expect("create test pipe"));
        assert!(pipe_at(&name).is_err(), "second instance must be rejected");

        for round in 0..2 {
            let client_name = name.clone();
            let client = std::thread::spawn(move || {
                let mut f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&client_name)
                    .expect("open pipe");
                writeln!(f, "60 150 1080 2424").expect("write request");
                let mut reply = String::new();
                BufReader::new(f).read_line(&mut reply).expect("read reply");
                reply
            });
            assert!(connect_client(pipe.0), "round {round} connect");
            let line = read_line(pipe.0, REQUEST_TIMEOUT).expect("read line");
            assert_eq!(line.trim(), "60 150 1080 2424");
            write_line(pipe.0, "ok", REQUEST_TIMEOUT).expect("write reply");
            assert_eq!(client.join().unwrap().trim(), "ok");
            // SAFETY: persistent test pipe handle.
            let _ = unsafe { DisconnectNamedPipe(pipe.0) };
            assert!(
                pipe_at(&name).is_err(),
                "pipe name must stay owned after disconnect (round {round})"
            );
        }
    }

    #[test]
    fn stalled_client_times_out_and_next_client_succeeds() {
        let name = test_pipe_name();
        let pipe = OwnedHandle(pipe_at(&name).expect("create test pipe"));
        let (done_tx, done_rx) = mpsc::channel();
        let stall_name = name.clone();
        let stalled = std::thread::spawn(move || {
            let _f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&stall_name)
                .expect("open stalled pipe");
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        assert!(connect_client(pipe.0));
        let start = Instant::now();
        assert!(read_line(pipe.0, Duration::from_millis(150)).is_err());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "read_line hung past timeout: {:?}",
            start.elapsed()
        );
        // SAFETY: persistent test pipe handle.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
        let _ = done_tx.send(());
        stalled.join().unwrap();

        let ok_name = name.clone();
        let client = std::thread::spawn(move || {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&ok_name)
                .expect("open second pipe");
            writeln!(f, "60 150 1080 2424").expect("write");
            let mut reply = String::new();
            BufReader::new(f).read_line(&mut reply).expect("read");
            reply
        });
        assert!(connect_client(pipe.0));
        assert_eq!(
            read_line(pipe.0, REQUEST_TIMEOUT).unwrap().trim(),
            "60 150 1080 2424"
        );
        write_line(pipe.0, "ok", REQUEST_TIMEOUT).unwrap();
        assert_eq!(client.join().unwrap().trim(), "ok");
        // SAFETY: persistent test pipe handle.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
}
