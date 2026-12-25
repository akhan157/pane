//! The process that reaches the desktop the user's programs cannot. It serves one connection and
//! ends with it.

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::FromRawHandle;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetSystemMetrics, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN,
};
use windows::core::PWSTR;

use crate::server::{Handle, prompts_allowed};
use crate::wire::{self, LARGEST, Look, State};

/// Started by the service, with its connection and the process at the other end.
pub fn run(args: &[String]) -> Result<()> {
    let number = |i: usize| -> Result<HANDLE> {
        let text = args.get(i).context("only the service can start this")?;
        Ok(HANDLE(text.parse::<usize>()? as *mut c_void))
    };
    let (pipe, daemon) = (number(0)?, Handle(number(1)?));
    // SAFETY: the service made this one for us.
    let mut pipe = unsafe { File::from_raw_handle(pipe.0) };
    // SAFETY: only changes what this process is told.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut kind = [0];
    pipe.read_exact(&mut kind)?;
    // Both end when the daemon closes the connection or is gone.
    match kind[0] {
        wire::HANDS => press(&mut pipe),
        wire::EYES => look(&mut pipe, &daemon),
        _ => bail!("not a request"),
    }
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
            let mut name = [0u16; 64];
            let named = GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of_val(&name) as u32,
                None,
            );
            if let Err(err) = named.and_then(|()| SetThreadDesktop(desktop)) {
                let _ = CloseDesktop(desktop);
                return Err(err.into());
            }
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            self.name = String::from_utf16_lossy(&name[..len]);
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

fn press(pipe: &mut File) -> Result<()> {
    let prompts = prompts_allowed();
    let mut front = Front::default();
    loop {
        let mut count = [0; 2];
        pipe.read_exact(&mut count)?;
        let mut data = vec![0; wire::length(count).context("not a number of inputs")?];
        pipe.read_exact(&mut data)?;
        let inputs = wire::unpack(&data).context("not an input")?;
        // Asked every time, as both may change between one key and the next. If the desktop changes
        // after this, Windows refuses the input.
        if front.follow().is_ok() && may_press(&front.name, prompts, locked()) {
            // SAFETY: the size is that of the elements.
            unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        }
    }
}

/// While only the clock is shown the PC is locked too, but that is on the user's own desktop, which the
/// daemon reaches by itself.
fn may_press(desktop: &str, prompts: bool, locked: bool) -> bool {
    let is = |name: &str| desktop.eq_ignore_ascii_case(name);
    prompts || !is("Default") && (locked || is("Screen-saver"))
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

fn look(pipe: &mut File, daemon: &Handle) -> Result<()> {
    let mut place = [0; 16];
    pipe.read_exact(&mut place)?;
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
        pipe.write_all(&(theirs.0 as u64).to_le_bytes())?;
        std::slice::from_raw_parts_mut(view.Value.cast::<u8>(), size)
    };
    let copier = Copier::new(width, height)?;
    // SAFETY: the bitmap has that size, and is only written to by `copy`.
    let fresh = || unsafe { std::slice::from_raw_parts(copier.pixels, size) };
    let mut front = Front::default();
    loop {
        // The daemon reads the picture until it asks for the next one.
        pipe.read_exact(&mut [0])?;
        let apart = front.follow().is_ok() && !front.is("Default");
        let mut now = Look {
            state: match (apart, apart && locked()) {
                (false, _) => State::Gone,
                (_, true) => State::Locked,
                _ => State::Prompt,
            },
            rows: (0, 0),
            pointer: None,
        };
        // Fails while the desktop changes. The next one is right again.
        if apart && copier.copy(area).is_ok() {
            now.rows = update(shared, fresh(), stride);
            now.pointer = pointer().map(|(x, y)| (x - area[0], y - area[1]));
        }
        pipe.write_all(&now.pack())?;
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
        assert!(may_press("Winlogon", false, true));
        assert!(!may_press("Winlogon", false, false), "a prompt");
        assert!(!may_press("Default", false, true), "the clock");
        assert!(!may_press("Default", false, false));
        assert!(may_press("Winlogon", true, false) && may_press("Default", true, false));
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
