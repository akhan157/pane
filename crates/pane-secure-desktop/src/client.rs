//! The daemon's side: notices when its own reach ends, and asks the helper then.

use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::IntoRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, HWND, POINT};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Services::SERVICE_QUERY_STATUS;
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

use crate::helper::{USERS, name};
use crate::pipe::{Handle, Pipe};
use crate::server::{SERVICE, prompts_allowed};
use crate::service;
use crate::wire::{self, Desk, LOOK_LEN, Look, State};

/// Until the service has started and answers.
const PATIENCE: Duration = Duration::from_secs(3);
/// Until the helper has started, or done what it was asked.
const ANSWER: Duration = Duration::from_secs(2);
/// After it did not work.
const PAUSE: Duration = Duration::from_secs(3);
/// While Windows locks, the page for the password is there for a moment before the clock is.
const SETTLE: Duration = Duration::from_millis(300);

/// Whether another desktop than the user's is in front, where this process sees and reaches nothing.
pub fn is_apart() -> bool {
    // SAFETY: closed right away.
    unsafe {
        let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return true;
        };
        // That of a screen saver can be opened, but is another one all the same.
        let name = name(desktop);
        let _ = CloseDesktop(desktop);
        !name.is_ok_and(|name| name.eq_ignore_ascii_case(USERS))
    }
}

/// Starts the service without waiting: Windows may keep whoever asks for half a minute.
fn start_soon() -> Result<()> {
    static STARTING: AtomicBool = AtomicBool::new(false);
    service::open(SERVICE, SERVICE_QUERY_STATUS)
        .context("Pane's service for the lock screen is missing")?;
    if STARTING.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let starter = thread::Builder::new().name("pane-start-service".into());
    let started = starter.spawn(|| {
        if let Err(err) = service::start(SERVICE) {
            warn!("Pane's service for the lock screen does not start: {err:#}");
        }
        STARTING.store(false, Ordering::SeqCst);
    });
    if started.is_err() {
        STARTING.store(false, Ordering::SeqCst);
    }
    started.map(|_| ()).map_err(Into::into)
}

/// Asks the service for a helper. Gives up as soon as `stop` is set, if there is one.
fn connect(kind: u8, stop: Option<Arc<AtomicBool>>) -> Result<Pipe> {
    let deadline = Instant::now() + PATIENCE;
    let pipe = loop {
        let opened = OpenOptions::new()
            .access_mode(wire::PIPE_RIGHTS)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            // Whoever is at the other end may ask who this is, but not act as this user.
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(wire::PIPE);
        match opened {
            Ok(pipe) => {
                let pipe = Handle(HANDLE(pipe.into_raw_handle()));
                // Passwords go through here, so it has to be the service and not a program with the
                // same name.
                let mut owner = 0;
                // SAFETY: a plain query.
                unsafe { GetNamedPipeServerProcessId(pipe.0, &mut owner)? };
                match service::process(SERVICE)? {
                    Some(service) if service == owner => break pipe,
                    Some(_) => bail!("another program pretends to be Pane's service"),
                    // It is just starting or ending.
                    None => {}
                }
            }
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) => {
                start_soon()?;
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {}
            Err(err) => return Err(err.into()),
        }
        if Instant::now() > deadline {
            bail!("Pane's service for the lock screen does not answer");
        }
        if stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
            bail!("not needed any more");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let pipe = Pipe::new(pipe, stop)?;
    pipe.write(&[kind], ANSWER)?;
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
    pipe: Pipe,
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
    /// Whether this is what is there now. While the desktop changes it is not known.
    pub seen: bool,
    pub pixels: &'a [u8],
    pub stride: usize,
    /// Rows that changed: the first, and the one after the last.
    pub rows: (u32, u32),
    /// Where the pointer is, if there is one.
    pub pointer: Option<(i32, i32)>,
}

impl View {
    /// Once `stop` is set, this and every later call ends early.
    pub fn open(
        [x, y]: [i32; 2],
        [width, height]: [u32; 2],
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let mut pipe = connect(wire::EYES, Some(stop))?;
        let mut place = Vec::with_capacity(16);
        for n in [x, y, width as i32, height as i32] {
            place.extend(n.to_le_bytes());
        }
        pipe.write(&place, ANSWER)?;
        let mut section = [0; 8];
        // Not cut short by `stop`: the memory already belongs to this process, and only this tells where.
        let stop = pipe.stop.take();
        pipe.read(&mut section, ANSWER)?;
        pipe.stop = stop;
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
        self.pipe.write(&[1], ANSWER)?;
        let mut answer = [0; LOOK_LEN];
        self.pipe.read(&mut answer, ANSWER)?;
        let look = Look::unpack(&answer).context("not an answer")?;
        if self.state.0 != look.state {
            self.state = (look.state, Instant::now());
        }
        match look.state {
            // Nobody should type into what they do not see.
            State::Prompt | State::Locked if !look.seen => {}
            State::Gone => tell(Shown::Desktop),
            State::Prompt => tell(Shown::Prompt),
            State::Locked if self.state.1.elapsed() > SETTLE => tell(Shown::Lock),
            State::Locked => {}
        }
        Ok((look.state != State::Gone).then(|| Picture {
            seen: look.seen,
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

/// Asks for one picture, to see whether everything is set up.
pub fn check() -> Result<()> {
    View::open([0, 0], [64, 64], Arc::default())?.look()?;
    Ok(())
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
fn belongs_above(window: HWND) -> bool {
    static OWN: OnceLock<Option<u32>> = OnceLock::new();
    // The same window is asked about for every key.
    static LAST: Mutex<Option<(isize, u32, bool)>> = Mutex::new(None);
    let mut process = 0;
    // SAFETY: a plain query.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    if process == 0 {
        // There is none, or it has just closed.
        return false;
    }
    let id = window.0 as isize;
    let last = *LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((.., above)) = last.filter(|l| (l.0, l.1) == (id, process)) {
        return above;
    }
    // SAFETY: plain queries.
    let above = unsafe {
        let own = *OWN.get_or_init(|| level(GetCurrentProcess()));
        let theirs = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process)
            .map(Handle)
            .ok()
            .and_then(|process| level(process.0));
        theirs.is_none_or(|theirs| own.is_some_and(|own| theirs > own))
    };
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some((id, process, above));
    above
}

/// Whether input on the user's desktop has to go through [`Hands`] now, and may. `click` if it is for
/// what is under the pointer.
pub fn is_above(click: bool) -> bool {
    static PROMPTS: OnceLock<bool> = OnceLock::new();
    if !*PROMPTS.get_or_init(prompts_allowed) {
        return false;
    }
    // SAFETY: plain queries.
    unsafe {
        let mut at = POINT::default();
        belongs_above(GetForegroundWindow())
            || click && GetCursorPos(&mut at).is_ok() && belongs_above(WindowFromPoint(at))
    }
}

/// Input that waited for longer than this is not what the user wants any more.
const STALE: Duration = Duration::from_millis(1500);
/// The helper ends when nothing was pressed for so long.
const REST: Duration = Duration::from_secs(30);
/// Long texts are many inputs.
const QUEUE: usize = 1024;

/// What was packed, and when.
type Batch = (Instant, Vec<u8>);

/// Presses keys and buttons out of reach. That may take a moment, so it has its own thread.
#[derive(Default)]
pub struct Hands {
    queue: Option<SyncSender<Batch>>,
    ended: Arc<AtomicBool>,
}

impl Drop for Hands {
    /// What still waits is not done any more. The helper lets go of everything by itself.
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

impl Hands {
    /// Returns whether it is passed on. The helper drops what it may not do, and what does not belong
    /// to the desktop that is in front by then.
    pub fn send(&mut self, desk: Desk, inputs: &[INPUT]) -> bool {
        if self.queue.is_none() {
            let (queue, batches) = sync_channel(QUEUE);
            let carrier = thread::Builder::new().name("pane-hands".into());
            let ended = Arc::clone(&self.ended);
            if let Err(err) = carrier.spawn(move || carry(&batches, &ended)) {
                warn!("Cannot reach other desktops: {err}");
                return false;
            }
            self.queue = Some(queue);
        }
        let Some(queue) = &self.queue else {
            return false;
        };
        let now = Instant::now();
        inputs
            .chunks(wire::MOST)
            .all(|some| queue.try_send((now, wire::pack(desk, some))).is_ok())
    }
}

/// Hands inputs over in their order until `ended`.
fn carry(batches: &Receiver<Batch>, ended: &Arc<AtomicBool>) {
    let mut helper: Option<Pipe> = None;
    let mut failed: Option<Instant> = None;
    loop {
        let (at, batch) = match batches.recv_timeout(REST) {
            Ok(batch) => batch,
            Err(RecvTimeoutError::Timeout) => {
                helper = None;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if ended.load(Ordering::SeqCst) {
            return;
        }
        if at.elapsed() > STALE {
            // It may have been the end of a key press. The helper lets go of everything when it ends.
            helper = None;
            continue;
        }
        if helper.is_none() && failed.is_none_or(|at| at.elapsed() > PAUSE) {
            match connect(wire::HANDS, Some(Arc::clone(ended))) {
                Ok(pipe) => {
                    info!("Keys go to a desktop or program that is out of reach");
                    helper = Some(pipe);
                }
                Err(err) => {
                    warn!("The lock screen and administrator prompts are out of reach: {err:#}");
                    failed = Some(Instant::now());
                }
            }
        }
        let left = STALE.saturating_sub(at.elapsed());
        if left.is_zero() {
            helper = None;
            continue;
        }
        if let Some(pipe) = &helper
            && let Err(err) = pipe.write(&batch, left)
        {
            warn!("The helper for keys is gone: {err:#}");
            helper = None;
        }
    }
}
