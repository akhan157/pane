//! The daemon's side: notices when its own reach ends, and asks the helper then.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, HWND, POINT};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint,
};

use crate::server::{Handle, SERVICE, prompts_allowed};
use crate::service;
use crate::wire::{self, LOOK_LEN, Look, State};

const PATIENCE: Duration = Duration::from_secs(3);
/// After it did not work.
const PAUSE: Duration = Duration::from_secs(3);
/// While Windows locks, the page for the password is there for a moment before the clock is.
const SETTLE: Duration = Duration::from_millis(300);

/// Whether a desktop is in front that this process cannot reach.
pub fn is_apart() -> bool {
    // SAFETY: closed right away.
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(desktop) => {
                let _ = CloseDesktop(desktop);
                false
            }
            Err(_) => true,
        }
    }
}

fn connect(kind: u8) -> Result<File> {
    let deadline = Instant::now() + PATIENCE;
    let mut pipe = loop {
        let opened = OpenOptions::new()
            .access_mode(wire::PIPE_RIGHTS)
            // Whoever is at the other end may not act as this user.
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(wire::PIPE);
        let err = match opened {
            Ok(pipe) => break pipe,
            Err(err) => err,
        };
        let is = |code: u32| err.raw_os_error() == Some(code as i32);
        if is(ERROR_FILE_NOT_FOUND.0) {
            service::start(SERVICE).context("Pane's service for the lock screen is missing")?;
        } else if !is(ERROR_PIPE_BUSY.0) {
            return Err(err.into());
        }
        if Instant::now() > deadline {
            bail!("Pane's service for the lock screen does not answer");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Passwords go through here, so it has to be the service and not a program with the same name.
    let mut owner = 0;
    // SAFETY: a plain query.
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut owner)? };
    if owner == 0 || owner != service::process(SERVICE)? {
        bail!("another program pretends to be Pane's service");
    }
    pipe.write_all(&[kind])?;
    Ok(pipe)
}

// ---- What is shown ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shown {
    /// The user's own desktop.
    #[default]
    Desktop,
    /// Where the password goes.
    Lock,
    Prompt,
}

type Listener = dyn Fn(Shown) + Send + Sync;

#[derive(Default)]
struct Told {
    shown: Shown,
    listeners: Vec<Weak<Listener>>,
}

fn told() -> MutexGuard<'static, Told> {
    static TOLD: OnceLock<Mutex<Told>> = OnceLock::new();
    TOLD.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// What the picture shows now.
pub fn shown() -> Shown {
    told().shown
}

/// Calls `listener` when that changes, as long as the result is kept.
pub fn watch(listener: impl Fn(Shown) + Send + Sync + 'static) -> Arc<dyn Fn(Shown) + Send + Sync> {
    let listener: Arc<Listener> = Arc::new(listener);
    told().listeners.push(Arc::downgrade(&listener));
    listener
}

fn tell(shown: Shown) {
    let listeners: Vec<_> = {
        let mut told = told();
        if std::mem::replace(&mut told.shown, shown) == shown {
            return;
        }
        told.listeners.retain(|l| l.strong_count() > 0);
        told.listeners.iter().filter_map(Weak::upgrade).collect()
    };
    for listener in listeners {
        listener(shown);
    }
}

// ---- The picture ----

/// Shows a part of the desktop that is out of reach.
pub struct View {
    pipe: File,
    pixels: MEMORY_MAPPED_VIEW_ADDRESS,
    stride: usize,
    size: usize,
    _section: Handle,
    /// Since when it shows this.
    state: (State, Instant),
}

// SAFETY: memory that can be read from anywhere.
unsafe impl Send for View {}

#[derive(Debug)]
pub struct Picture<'a> {
    pub pixels: &'a [u8],
    pub stride: usize,
    /// Rows that changed: the first, and the one after the last.
    pub rows: (u32, u32),
    /// Where the pointer is, if there is one.
    pub pointer: Option<(i32, i32)>,
}

impl View {
    pub fn open(x: i32, y: i32, width: u32, height: u32) -> Result<Self> {
        let mut pipe = connect(wire::EYES)?;
        let mut place = Vec::with_capacity(16);
        for n in [x, y, width as i32, height as i32] {
            place.extend(n.to_le_bytes());
        }
        pipe.write_all(&place)?;
        let mut section = [0; 8];
        pipe.read_exact(&mut section)?;
        let section = Handle(HANDLE(u64::from_le_bytes(section) as usize as *mut _));
        let stride = width as usize * 4;
        let size = stride * height as usize;
        // SAFETY: a section of that size, which the helper made for this process.
        let pixels = unsafe { MapViewOfFile(section.0, FILE_MAP_READ, 0, 0, size) };
        if pixels.Value.is_null() {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(Self {
            pipe,
            pixels,
            stride,
            size,
            _section: section,
            state: (State::Gone, Instant::now()),
        })
    }

    /// What it looks like now, or `None` when the user's own desktop is back.
    pub fn look(&mut self) -> Result<Option<Picture<'_>>> {
        self.pipe.write_all(&[1])?;
        let mut answer = [0; LOOK_LEN];
        self.pipe.read_exact(&mut answer)?;
        let look = Look::unpack(&answer).context("not an answer")?;
        if self.state.0 != look.state {
            self.state = (look.state, Instant::now());
        }
        match look.state {
            State::Gone => tell(Shown::Desktop),
            State::Prompt => tell(Shown::Prompt),
            State::Locked if self.state.1.elapsed() > SETTLE => tell(Shown::Lock),
            State::Locked => {}
        }
        Ok((look.state != State::Gone).then(|| Picture {
            // SAFETY: mapped until drop. The helper only writes while it answers.
            pixels: unsafe {
                std::slice::from_raw_parts(self.pixels.Value.cast::<u8>(), self.size)
            },
            stride: self.stride,
            rows: look.rows,
            pointer: look.pointer,
        }))
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: mapped in `open`.
        let _ = unsafe { UnmapViewOfFile(self.pixels) };
        tell(Shown::Desktop);
    }
}

// ---- Keys and buttons ----

/// How far a program may reach, as Windows counts it.
fn level(process: HANDLE) -> Option<u32> {
    // SAFETY: the buffer has the size that is given along, and room for what it points to.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let token = Handle(token);
        let mut label = [0u64; 16];
        let mut len = 0;
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr().cast()),
            size_of_val(&label) as u32,
            &mut len,
        )
        .ok()?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last))
    }
}

/// Whether `window` belongs to a program that ignores input from this one.
fn is_above(window: HWND) -> bool {
    static OWN: OnceLock<Option<u32>> = OnceLock::new();
    // The same window is asked about for every key.
    static LAST: Mutex<Option<(isize, bool)>> = Mutex::new(None);
    if window.is_invalid() {
        return false;
    }
    let id = window.0 as isize;
    let last = *LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, above)) = last.filter(|l| l.0 == id) {
        return above;
    }
    // SAFETY: plain queries.
    let above = unsafe {
        let own = *OWN.get_or_init(|| level(GetCurrentProcess()));
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        let theirs = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process)
            .map(Handle)
            .ok()
            .and_then(|process| level(process.0));
        theirs.is_none_or(|theirs| own.is_some_and(|own| theirs > own))
    };
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some((id, above));
    above
}

/// Whether input has to go through [`Hands`] now. `click` if it is for what is under the pointer.
pub fn needs_hands(click: bool) -> bool {
    if is_apart() {
        return true;
    }
    static PROMPTS: OnceLock<bool> = OnceLock::new();
    if !*PROMPTS.get_or_init(prompts_allowed) {
        return false;
    }
    // SAFETY: plain queries.
    unsafe {
        let mut at = POINT::default();
        is_above(GetForegroundWindow())
            || click && GetCursorPos(&mut at).is_ok() && is_above(WindowFromPoint(at))
    }
}

/// Presses keys and buttons out of reach.
#[derive(Default)]
pub struct Hands {
    pipe: Option<File>,
    failed: Option<Instant>,
}

impl Hands {
    /// Returns whether it was passed on. The helper may still not be allowed to do it.
    pub fn send(&mut self, inputs: &[INPUT]) -> bool {
        if self.pipe.is_none() {
            if self.failed.is_some_and(|at| at.elapsed() < PAUSE) {
                return false;
            }
            match connect(wire::HANDS) {
                Ok(pipe) => {
                    info!("Keys go to a desktop or program that is out of reach");
                    self.pipe = Some(pipe);
                }
                Err(err) => {
                    warn!("The lock screen and administrator prompts are out of reach: {err:#}");
                    self.failed = Some(Instant::now());
                    return false;
                }
            }
        }
        let Some(pipe) = &mut self.pipe else {
            return false;
        };
        for some in inputs.chunks(wire::MOST) {
            if let Err(err) = pipe.write_all(&wire::pack(some)) {
                debug!("The helper is gone: {err}");
                self.pipe = None;
                return false;
            }
        }
        true
    }
}
