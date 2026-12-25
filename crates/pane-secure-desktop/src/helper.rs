//! The process that reaches the desktop the user's programs cannot. It serves one connection and
//! ends with it.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DUPLICATE_SAME_ACCESS, DuplicateHandle,
    GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetForegroundWindow, GetSystemMetrics,
    GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
};
use windows::core::PWSTR;

use crate::pipe::{Handle, Pipe};
use crate::server::{image, prompts_allowed};
use crate::wire::{self, Desk, HEAD, Held, LARGEST, Look, State};

/// A connection that is not used for so long is given up. The daemon does so earlier.
const HANDS_IDLE: Duration = Duration::from_secs(60);
const EYES_IDLE: Duration = Duration::from_secs(20);
/// For what the other end does at once.
const PATIENCE: Duration = Duration::from_secs(2);
/// While the desktop changes there is no picture. For longer than this, something is wrong.
const BLIND: Duration = Duration::from_secs(3);

/// Started by the service: its process, its handles of the connection and of the daemon, and what the
/// daemon wants.
pub fn run(args: &[String]) -> Result<()> {
    let number = |i: usize| -> Result<usize> {
        let text = args.get(i).context("only the service can start this")?;
        Ok(text.parse()?)
    };
    // SAFETY: only changes what this process is told, and where it looks for code.
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // SAFETY: the service keeps both open as long as this process runs.
    let (pipe, daemon) = unsafe {
        let service = Handle(OpenProcess(PROCESS_DUP_HANDLE, false, number(0)? as u32)?);
        let take = |theirs: usize| -> Result<Handle> {
            let mut own = HANDLE::default();
            DuplicateHandle(
                service.0,
                HANDLE(theirs as *mut c_void),
                GetCurrentProcess(),
                &mut own,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )?;
            Ok(Handle(own))
        };
        (take(number(1)?)?, take(number(2)?)?)
    };
    let pipe = Pipe::new(pipe, None)?;
    // Both end when the daemon closes the connection or is gone.
    match u8::try_from(number(3)?)? {
        wire::HANDS => press(&pipe),
        wire::EYES => look(&pipe, &daemon),
        _ => bail!("not a request"),
    }
}

/// What the desktop with the user's programs is called.
pub const USERS: &str = "Default";

pub fn name(desktop: HDESK) -> windows::core::Result<String> {
    let mut name = [0u16; 64];
    // SAFETY: the size is that of the buffer.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )?;
    }
    let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    Ok(String::from_utf16_lossy(&name[..len]))
}

/// The desktop that is in front now. This thread works on it.
#[derive(Default)]
struct Front {
    desktop: Option<HDESK>,
    name: String,
}

impl Front {
    fn follow(&mut self) -> Result<()> {
        // SAFETY: the old one is closed once the thread has left it.
        unsafe {
            let desktop = OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
            )?;
            match name(desktop).and_then(|name| SetThreadDesktop(desktop).map(|()| name)) {
                Ok(name) => self.name = name,
                Err(err) => {
                    let _ = CloseDesktop(desktop);
                    return Err(err.into());
                }
            }
            if let Some(old) = self.desktop.replace(desktop) {
                let _ = CloseDesktop(old);
            }
        }
        Ok(())
    }

    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }
}

fn locked() -> bool {
    // Windows counts the other way round than one would think.
    const LOCKED: i32 = 0;
    let mut info = PWSTR::null();
    let mut len = 0;
    // SAFETY: what Windows returns has the size it says, and is freed once.
    unsafe {
        let asked = WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut info,
            &mut len,
        );
        if asked.is_err() || info.is_null() {
            return false;
        }
        let known = len as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*info.0.cast::<WTSINFOEXW>();
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == LOCKED
        };
        WTSFreeMemory(info.0.cast());
        known
    }
}

// ---- Keys and buttons ----

fn press(pipe: &Pipe) -> Result<()> {
    let prompts = prompts_allowed();
    let mut front = Front::default();
    let mut held = Held::default();
    let ended = loop {
        let next = || -> Result<(Desk, Vec<INPUT>)> {
            let mut head = [0; HEAD];
            pipe.read(&mut head, HANDS_IDLE)?;
            let (desk, len) = wire::head(head).context("not a number of inputs")?;
            let mut data = vec![0; len];
            pipe.read(&mut data, PATIENCE)?;
            Ok((desk, wire::unpack(&data).context("not an input")?))
        };
        match next() {
            Ok((desk, inputs)) => pass(&mut front, desk, prompts, &mut held, &inputs),
            Err(err) => break err,
        }
    };
    // Nobody else would let go of them.
    let ups = held.release();
    if !ups.is_empty() {
        for desk in [Desk::Apart, Desk::User] {
            pass(&mut front, desk, prompts, &mut held, &ups);
        }
    }
    Err(ended)
}

fn pass(front: &mut Front, desk: Desk, prompts: bool, held: &mut Held, inputs: &[INPUT]) {
    // Asked right before, as all of it may change between one key and the next.
    if front.follow().is_err() {
        return;
    }
    let signing_in = || locked() && front_is_sign_in();
    let mut inputs = inputs.to_vec();
    match may_press(&front.name, desk, prompts, signing_in) {
        May::Nothing => return,
        May::Move => inputs.retain(wire::is_move),
        May::All => {}
    }
    if inputs.is_empty() {
        return;
    }
    // SAFETY: the size is that of the elements.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    held.note(&inputs[..(sent as usize).min(inputs.len())]);
}

#[derive(Debug, PartialEq, Eq)]
enum May {
    Nothing,
    Move,
    All,
}

/// While only the clock is shown the PC is locked too, but that is on the user's own desktop, which the
/// daemon reaches by itself.
fn may_press(front: &str, meant: Desk, prompts: bool, signing_in: impl FnOnce() -> bool) -> May {
    let is = |name: &str| front.eq_ignore_ascii_case(name);
    if is(USERS) != (meant == Desk::User) {
        return May::Nothing;
    }
    if prompts && meant != Desk::SignIn || is("Winlogon") && signing_in() {
        return May::All;
    }
    // Any program may make a desktop with this name and put a prompt there. Moving the pointer is all
    // it takes to end a real one.
    if is("Screen-saver") {
        return May::Move;
    }
    May::Nothing
}

/// Whether the page for the password has the keyboard. Prompts use the same desktop, and may come up
/// in the moment the PC is unlocked.
fn front_is_sign_in() -> bool {
    let mut id = 0;
    // SAFETY: plain queries.
    let process = unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut id));
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).map(Handle)
    };
    // Only the system can open windows there, so the name says enough.
    process.is_ok_and(|process| {
        image(&process).is_ok_and(|path| {
            path.to_ascii_lowercase()
                .ends_with(r"\windows\system32\logonui.exe")
        })
    })
}

// ---- The picture ----

/// Copies a part of the screen into memory.
struct Copier {
    dc: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    pixels: *const u8,
}

impl Copier {
    fn new(width: i32, height: i32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // From top to bottom.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: undone on drop.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                bail!("no place to draw");
            }
            let made = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0);
            let bitmap = match made {
                Ok(bitmap) => bitmap,
                Err(err) => {
                    let _ = DeleteDC(dc);
                    return Err(err.into());
                }
            };
            Ok(Self {
                dc,
                bitmap,
                before: SelectObject(dc, bitmap.into()),
                pixels: pixels.cast(),
            })
        }
    }

    fn copy(&self, [x, y, width, height]: [i32; 4]) -> Result<()> {
        // SAFETY: plain drawing, and the screen is given back.
        unsafe {
            let screen = GetDC(None);
            let done = BitBlt(self.dc, 0, 0, width, height, Some(screen), x, y, SRCCOPY);
            ReleaseDC(None, screen);
            let _ = GdiFlush();
            Ok(done?)
        }
    }
}

impl Drop for Copier {
    fn drop(&mut self) {
        // SAFETY: made in `new`.
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

fn look(pipe: &Pipe, daemon: &Handle) -> Result<()> {
    let mut place = [0; 16];
    pipe.read(&mut place, PATIENCE)?;
    let n = |i: usize| i32::from_le_bytes(place[i * 4..][..4].try_into().unwrap());
    let area @ [_, _, width, height] = [n(0), n(1), n(2), n(3)];
    // SAFETY: only reads settings.
    let all = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN).min(LARGEST),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).min(LARGEST),
        )
    };
    if !(1..=all.0).contains(&width) || !(1..=all.1).contains(&height) {
        bail!("not a screen");
    }
    let (stride, rows) = (width as usize * 4, height as usize);
    let size = stride * rows;
    // The daemon can read it, but not change it or its size.
    // SAFETY: new memory of that size, zeroed. It lives until this process ends.
    let shared = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            (size as u64 >> 32) as u32,
            size as u32,
            None,
        )?;
        let view = MapViewOfFile(section, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size);
        if view.Value.is_null() {
            return Err(windows::core::Error::from_thread().into());
        }
        let mut theirs = HANDLE::default();
        DuplicateHandle(
            GetCurrentProcess(),
            section,
            daemon.0,
            &mut theirs,
            FILE_MAP_READ.0,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )?;
        if let Err(err) = pipe.write(&(theirs.0 as u64).to_le_bytes(), PATIENCE) {
            // It would never hear of it.
            let close = DUPLICATE_CLOSE_SOURCE;
            let _ = DuplicateHandle(
                daemon.0,
                theirs,
                HANDLE::default(),
                std::ptr::null_mut(),
                0,
                false,
                close,
            );
            return Err(err);
        }
        std::slice::from_raw_parts_mut(view.Value.cast::<u8>(), size)
    };
    let copier = Copier::new(width, height)?;
    // SAFETY: the bitmap has that size, and is only written to by `copy`.
    let fresh = || unsafe { std::slice::from_raw_parts(copier.pixels, size) };
    let mut front = Front::default();
    let mut seen_at = Instant::now();
    loop {
        // The daemon reads the picture until it asks for the next one.
        pipe.read(&mut [0], EYES_IDLE)?;
        let apart = front.follow().is_ok() && !front.is(USERS);
        let mut now = Look {
            state: match (apart, apart && locked()) {
                (false, _) => State::Gone,
                (_, true) => State::Locked,
                _ => State::Prompt,
            },
            seen: false,
            rows: (0, 0),
            pointer: None,
        };
        if apart && copier.copy(area).is_ok() {
            now.seen = true;
            now.rows = update(shared, fresh(), stride);
            now.pointer =
                pointer().map(|(x, y)| (x.saturating_sub(area[0]), y.saturating_sub(area[1])));
        }
        if now.seen || !apart {
            seen_at = Instant::now();
        } else if seen_at.elapsed() > BLIND {
            bail!("no picture of the desktop in front");
        }
        pipe.write(&now.pack(), PATIENCE)?;
    }
}

/// Takes over the rows that changed, and says which.
fn update(shown: &mut [u8], fresh: &[u8], stride: usize) -> (u32, u32) {
    let mut rows = (0, 0);
    let pairs = shown
        .chunks_exact_mut(stride)
        .zip(fresh.chunks_exact(stride));
    for (y, (to, from)) in pairs.enumerate() {
        if to != from {
            to.copy_from_slice(from);
            let y = y as u32;
            rows = if rows.1 == 0 {
                (y, y + 1)
            } else {
                (rows.0, y + 1)
            };
        }
    }
    rows
}

fn pointer() -> Option<(i32, i32)> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the size is set.
    unsafe { GetCursorInfo(&mut info).ok()? };
    (info.flags == CURSOR_SHOWING).then_some((info.ptScreenPos.x, info.ptScreenPos.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presses_only_where_it_may() {
        use Desk::{Apart, SignIn, User};
        let off = |front, meant, signing_in| may_press(front, meant, false, || signing_in);
        assert_eq!(off("Winlogon", Apart, true), May::All);
        assert_eq!(off("Winlogon", Apart, false), May::Nothing, "a prompt");
        assert_eq!(off("Default", User, true), May::Nothing, "the clock");
        assert_eq!(off("Default", User, false), May::Nothing);
        for signing_in in [true, false] {
            assert_eq!(off("Screen-saver", Apart, signing_in), May::Move);
            assert_eq!(off("My own", Apart, signing_in), May::Nothing);
        }
        let on = |front, meant| may_press(front, meant, true, || false);
        assert_eq!(on("Winlogon", Apart), May::All);
        assert_eq!(on("Default", User), May::All);
        assert_eq!(on("Default", Apart), May::Nothing, "too late");
        assert_eq!(on("Winlogon", User), May::Nothing);
        assert_eq!(on("Winlogon", SignIn), May::Nothing, "a password");
        assert_eq!(on("Default", SignIn), May::Nothing);
        assert_eq!(off("Winlogon", SignIn, true), May::All);
    }

    #[test]
    fn says_which_rows_changed() {
        let mut shown = vec![0; 40];
        let mut fresh = shown.clone();
        assert_eq!(update(&mut shown, &fresh, 8), (0, 0));
        fresh[9] = 1;
        fresh[25] = 1;
        assert_eq!(update(&mut shown, &fresh, 8), (1, 4));
        assert_eq!(shown, fresh);
        fresh[0] = 1;
        assert_eq!(update(&mut shown, &fresh, 8), (0, 1));
    }
}
