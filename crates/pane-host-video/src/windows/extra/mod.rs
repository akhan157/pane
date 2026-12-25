//! A screen that only the phone shows, in its shape.
//!
//! Windows takes extra monitors only from a driver, and only administrators may plug them in. So a
//! small service does that on request (`helper`). It holds the monitor for as long as the
//! connection to it is open: when this process ends, however it ends, the monitor is gone.

mod arrange;
mod helper;
mod request;

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use pane_secure_desktop::registry;
use tracing::{debug, info};
use windows::Win32::Devices::Display::{SDC_APPLY, SDC_TOPOLOGY_EXTEND, SetDisplayConfig};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
use windows::Win32::Graphics::Gdi::{
    CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISPLAY_DEVICEW, DM_PELSHEIGHT, DM_PELSWIDTH,
    EnumDisplayDevicesW,
};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::core::{HSTRING, PCWSTR, w};

use super::capture::{self, Output};
pub use helper::{install, installed, remove, serve};
use request::{LARGEST, Request, Size};

/// Loading the driver for the first time takes a third of a second here, later a tenth.
const PATIENCE: Duration = Duration::from_secs(8);
/// Windows may remember to show the same on all screens, or nothing on this one.
const ASK_AGAIN: Duration = Duration::from_millis(1500);
/// How long Windows gets to change the size before it is asked again.
const RESIZE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(10);
/// How long the monitor stays for the next stream: after turning the phone, or a short loss of
/// connection.
const KEEP: Duration = Duration::from_secs(3);

const OWN_KEY: PCWSTR = w!(r"Software\Pane");
/// Sizes that phones had, the latest first.
const SIZES: PCWSTR = w!("Sizes");

/// A monitor that Windows has as long as this exists.
struct Plugged {
    _connection: File,
    request: Request,
    name: String,
}

/// The one the last stream used, and which stream that was.
static KEPT: Mutex<(u64, Option<Plugged>)> = Mutex::new((0, None));

fn kept() -> MutexGuard<'static, (u64, Option<Plugged>)> {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn take_kept() -> Option<Plugged> {
    let mut kept = kept();
    kept.0 += 1;
    kept.1.take()
}

/// Removes a monitor that was kept for another stream, and waits until Windows is done with that.
pub fn tidy() {
    if take_kept().is_some() {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(1) && names().is_ok_and(|n| !n.is_empty()) {
            std::thread::sleep(POLL);
        }
    }
}

/// Exists until dropped, and a little longer.
pub struct ExtraScreen {
    plugged: Option<Plugged>,
    pub output: Output,
}

impl Drop for ExtraScreen {
    fn drop(&mut self) {
        let mut kept = kept();
        kept.0 += 1;
        kept.1 = self.plugged.take();
        let turn = kept.0;
        drop(kept);
        std::thread::spawn(move || {
            std::thread::sleep(KEEP);
            let mut kept = self::kept();
            if kept.0 == turn {
                kept.1 = None;
            }
        });
    }
}

impl ExtraScreen {
    pub fn open(size: Size, refresh_mhz: u32, scale_percent: u16) -> Result<Self> {
        // The driver's description of a monitor has no room for more.
        let size = (size.0.min(LARGEST), size.1.min(LARGEST));
        let hz = (refresh_mhz + 500) / 1000;
        let request = Request::new(size, &known_sizes(), hz, u32::from(scale_percent))
            .context("Windows cannot have a screen of that size.")?;
        remember(&request);
        let began = Instant::now();
        // Any that is there now is going away, and must not be taken for the new one.
        let mut old = names()?;
        let mut plugged = take_kept()
            .filter(|kept| kept.request.covers(&request) && old.contains(&kept.name))
            .map_or_else(|| plug_in(request, began + PATIENCE), Ok)?;
        old.retain(|name| *name != plugged.name);

        let mut arranged = false;
        let mut extended = false;
        let mut resized: Option<Instant> = None;
        let mut last = None;
        while began.elapsed() < PATIENCE {
            let outputs = capture::outputs().unwrap_or_default();
            old.retain(|name| outputs.iter().any(|o| o.name == *name));
            let (extra, others): (Vec<_>, Vec<_>) = outputs.into_iter().partition(is_extra);
            let found = extra.into_iter().find(|o| !old.contains(&o.name));
            let Some(output) = found else {
                last = None;
                if !std::mem::replace(&mut extended, began.elapsed() > ASK_AGAIN)
                    && began.elapsed() > ASK_AGAIN
                {
                    extend();
                }
                std::thread::sleep(POLL);
                continue;
            };
            if (output.rect.width, output.rect.height) != size {
                if resized.is_none_or(|at| at.elapsed() > RESIZE) {
                    resized = Some(Instant::now());
                    resize(&output, size);
                }
            } else if !arranged {
                arranged = true;
                let mut set: Vec<String> = others.iter().flat_map(monitors).collect();
                set.push(format!("{:08x}", plugged.request.serial()));
                if let Err(err) = arrange::make_main(&output.name, &set) {
                    debug!("The extra screen is not the main one: {err:#}");
                }
                if let Err(err) = arrange::set_scale(&output.name, u32::from(scale_percent)) {
                    debug!("Text on the extra screen has the size Windows recommends: {err:#}");
                }
            } else if last == Some(output.rect) {
                info!(
                    output = output.name,
                    ms = began.elapsed().as_millis() as u64,
                    "The extra screen is ready"
                );
                plugged.name = output.name.clone();
                return Ok(Self {
                    plugged: Some(plugged),
                    output,
                });
            }
            // Its place may still change right after it appeared.
            last = Some(output.rect);
            std::thread::sleep(POLL);
        }
        match last {
            Some(_) => bail!(
                "Windows gave the extra screen another size. If another virtual display driver is \
                 in use on the PC, turn it off."
            ),
            None => {
                bail!("The extra screen did not appear. Installing Pane again on the PC may help.")
            }
        }
    }
}

fn known_sizes() -> Vec<Size> {
    let text = registry::read(HKEY_CURRENT_USER, OWN_KEY, SIZES).unwrap_or_default();
    text.split(' ')
        .filter_map(|size| {
            let (w, h) = size.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        // Something else may have written there.
        .filter(|(w, h)| (320..=LARGEST).contains(w) && (320..=LARGEST).contains(h))
        .collect()
}

fn remember(request: &Request) {
    let sizes: Vec<String> = request
        .sizes()
        .iter()
        .filter(|(w, h)| w <= h)
        .map(|(w, h)| format!("{w}x{h}"))
        .collect();
    let _ = registry::write(HKEY_CURRENT_USER, OWN_KEY, SIZES, Some(&sizes.join(" ")));
}

fn plug_in(request: Request, deadline: Instant) -> Result<Plugged> {
    let connection = loop {
        let connection = connect(deadline)?;
        match ask(&connection, &request) {
            Ok(answer) if answer == "ok" => break connection,
            Ok(answer) if !answer.is_empty() => {
                bail!("Windows did not add the extra screen: {answer}")
            }
            // The service ended just now, because nobody had needed it for a while.
            _ if Instant::now() < deadline => debug!("Asking for an extra screen again"),
            _ => bail!("The PC's service for extra screens does not answer."),
        }
    };
    Ok(Plugged {
        _connection: connection,
        request,
        name: String::new(),
    })
}

fn ask(mut connection: &File, request: &Request) -> std::io::Result<String> {
    writeln!(connection, "{request}")?;
    let mut answer = String::new();
    BufReader::new(connection).read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

/// What Windows calls the monitors that show `output`. Several if they show the same.
fn monitors(output: &Output) -> Vec<String> {
    let name = HSTRING::from(format!(r"\\.\{}", output.name));
    let mut ids = Vec::new();
    loop {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // The name with which programs open the monitor. It differs between two of the same model.
        const PATH: u32 = 1;
        // SAFETY: the size is set.
        if !unsafe { EnumDisplayDevicesW(&name, ids.len() as u32, &mut device, PATH) }.as_bool() {
            return ids;
        }
        let id = String::from_utf16_lossy(&device.DeviceID);
        ids.push(id.trim_end_matches('\0').to_string());
    }
}

/// Whether `output` is one that Pane added, and shows nothing but that.
pub fn is_extra(output: &Output) -> bool {
    let monitors = monitors(output);
    !monitors.is_empty() && monitors.iter().all(|m| m.contains(request::MONITOR))
}

fn names() -> Result<Vec<String>> {
    let extra = capture::outputs()?.into_iter().filter(is_extra);
    Ok(extra.map(|o| o.name).collect())
}

fn extend() {
    // SAFETY: only says that every monitor shows its own part of the desktop.
    let code = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    debug!(code, "Asked Windows to use all screens");
}

fn resize(output: &Output, (width, height): Size) {
    let name = HSTRING::from(format!(r"\\.\{}", output.name));
    let mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
        dmPelsWidth: width,
        dmPelsHeight: height,
        ..Default::default()
    };
    // SAFETY: a monitor that only the phone shows.
    let result =
        unsafe { ChangeDisplaySettingsExW(&name, Some(&mode), None, CDS_TYPE::default(), None) };
    debug!(result = result.0, "Asked Windows for the right size");
}

/// Starts the service if it does not run, and waits while it is busy with a screen that is just
/// going away.
fn connect(deadline: Instant) -> Result<File> {
    loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            // Whoever is at the other end may not act as this user.
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(helper::PIPE);
        let err = match opened {
            Ok(connection) => return Ok(connection),
            Err(err) => err,
        };
        let is = |code: u32| err.raw_os_error() == Some(code as i32);
        if is(ERROR_FILE_NOT_FOUND.0) {
            helper::start().context(
                "Extra screens are not set up on the PC. Install Pane again and choose them.",
            )?;
        } else if !is(ERROR_PIPE_BUSY.0) {
            return Err(err).context("reach the service for extra screens");
        }
        if Instant::now() > deadline {
            bail!("The PC's service for extra screens does not answer.");
        }
        std::thread::sleep(POLL);
    }
}
