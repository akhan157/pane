//! Services of Windows: setting them up, starting and stopping them, and who may use them.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
    ERROR_SERVICE_NOT_ACTIVE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows::Win32::System::Services::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// The system may do everything, administrators and whoever sits at this PC may ask.
pub const PIPE_ACCESS: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;IU)");
/// The system and administrators as usual, whoever sits at this PC may start it and see if it runs.
const SERVICE_ACCESS: PCWSTR =
    w!("D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;LCRP;;;IU)");

/// Who may use something.
pub struct Access(PSECURITY_DESCRIPTOR);

impl Access {
    pub fn new(text: PCWSTR) -> Result<Self> {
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

    /// Valid as long as this exists.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

pub struct Service(pub SC_HANDLE);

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

pub fn open(name: PCWSTR, access: u32) -> Result<Service> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    // SAFETY: the manager is open.
    Ok(Service(unsafe { OpenServiceW(manager.0, name, access)? }))
}

pub fn start(name: PCWSTR) -> Result<()> {
    let service = open(name, SERVICE_START)?;
    // SAFETY: the service is open.
    match unsafe { StartServiceW(service.0, None) } {
        Err(err) if err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Err(err.into()),
        _ => Ok(()),
    }
}

/// The process it runs in. `None` unless it is ready, so also while it starts or ends.
pub fn process(name: PCWSTR) -> Result<Option<u32>> {
    let service = open(name, SERVICE_QUERY_STATUS)?;
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    // SAFETY: plain numbers, written into memory of their size.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(
            std::ptr::from_mut(&mut status).cast::<u8>(),
            size_of::<SERVICE_STATUS_PROCESS>(),
        );
        QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed)?;
    }
    let ready = status.dwCurrentState == SERVICE_RUNNING && status.dwProcessId != 0;
    Ok(ready.then_some(status.dwProcessId))
}

pub fn stop(service: &Service) -> Result<()> {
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
    bail!("the service does not stop")
}

/// A service that is this program with `argument` and runs when someone at this PC needs it. If
/// it exists it is brought up to date.
pub fn create(name: PCWSTR, title: PCWSTR, about: &str, argument: &str) -> Result<()> {
    let program = std::env::current_exe()?;
    let command = HSTRING::from(format!("\"{}\" {argument}", program.display()));
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    // SAFETY: all texts outlive the calls.
    unsafe {
        let made = CreateServiceW(
            manager.0,
            name,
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
                let service = open(name, SERVICE_ALL_ACCESS)?;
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
        let about = HSTRING::from(about);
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

/// Whether opening failed because there is no such service.
pub fn is_missing(err: &anyhow::Error) -> bool {
    err.downcast_ref::<windows::core::Error>()
        .is_some_and(|err| err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult())
}

/// Stops it and takes it off this PC. Fine if it is not there.
pub fn delete(name: PCWSTR) -> Result<()> {
    let service = match open(name, SERVICE_ALL_ACCESS) {
        Err(err) if is_missing(&err) => return Ok(()),
        other => other?,
    };
    // Marked in any case, so that at least nobody can start it again.
    let stopped = stop(&service);
    // SAFETY: the service is open.
    unsafe { DeleteService(service.0) }.context("remove the service")?;
    stopped
}
