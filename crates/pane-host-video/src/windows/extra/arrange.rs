//! Makes the extra screen the main one, so that windows, the start menu and notifications open
//! where the phone's owner looks.
//!
//! Windows remembers the arrangement for every set of monitors: without the extra screen everything
//! is as before, and with it, what was last chosen in its settings. So Pane arranges each set once.

use anyhow::{Context, Result};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{POINTL, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_DWORD, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

const ARRANGED: PCWSTR = w!(r"Software\Pane\Arranged");

struct Config {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

impl Config {
    fn now() -> Result<Self> {
        let (mut paths, mut modes) = (0, 0);
        // SAFETY: the sizes are those of the lists.
        unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes).ok()?;
            let mut now = Self {
                paths: vec![Default::default(); paths as usize],
                modes: vec![Default::default(); modes as usize],
            };
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut paths,
                now.paths.as_mut_ptr(),
                &mut modes,
                now.modes.as_mut_ptr(),
                None,
            )
            .ok()?;
            now.paths.truncate(paths as usize);
            now.modes.truncate(modes as usize);
            Ok(now)
        }
    }

    /// What shows the desktop area `name` (`DISPLAY1`).
    fn source(&self, name: &str) -> Option<&DISPLAYCONFIG_PATH_SOURCE_INFO> {
        self.paths.iter().map(|path| &path.sourceInfo).find(|info| {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(
                    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    info,
                ),
                ..Default::default()
            };
            // SAFETY: type and size belong to this struct.
            let code = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) };
            let found = String::from_utf16_lossy(&source.viewGdiDeviceName);
            code == 0 && found.trim_end_matches('\0').trim_start_matches(r"\\.\") == name
        })
    }

    /// Where the desktop area `name` begins.
    fn origin(&self, name: &str) -> Option<POINTL> {
        let source = self.source(name)?;
        self.modes
            .iter()
            .find(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                    && m.id == source.id
                    && m.adapterId == source.adapterId
            })
            // SAFETY: the type says which part is valid.
            .map(|m| unsafe { m.Anonymous.sourceMode.position })
    }
}

fn header<T>(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    source: &DISPLAYCONFIG_PATH_SOURCE_INFO,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: source.adapterId,
        id: source.id,
    }
}

/// The text sizes in Windows' settings.
const SCALES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

// Windows' own settings use these two. They are not documented, but have been the same since
// Windows 8.1. Steps count from the size Windows recommends.
const GET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
const SET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);

#[repr(C)]
struct ScaleRange {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    smallest: i32,
    now: i32,
    largest: i32,
}

#[repr(C)]
struct NewScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    step: i32,
}

/// The step that comes closest to `percent`, if it is not the one in use. `None` too if Windows
/// answers something unexpected.
fn step_for(percent: u32, smallest: i32, now: i32, largest: i32) -> Option<i32> {
    let count = SCALES.len() as i32;
    let steps = smallest..=largest;
    if !(1 - count..=0).contains(&smallest) || !steps.contains(&now) {
        return None;
    }
    // The smallest step is always the first size.
    let sizes = SCALES.iter().zip(steps);
    let (_, step) = sizes.min_by_key(|(size, _)| size.abs_diff(percent))?;
    (step != now).then_some(step)
}

/// Sets how large text is on `name`, as far as Windows allows it for a screen of that size.
pub fn set_scale(name: &str, percent: u32) -> Result<()> {
    let config = Config::now()?;
    let source = config.source(name).context("the screen is gone")?;
    let mut range = ScaleRange {
        header: header::<ScaleRange>(GET_SCALE, source),
        smallest: 0,
        now: 0,
        largest: 0,
    };
    // SAFETY: the size is that of the struct. Windows refuses it if it expects another one.
    let code = unsafe { DisplayConfigGetDeviceInfo(&mut range.header) };
    WIN32_ERROR(code as u32).ok()?;
    if let Some(step) = step_for(percent, range.smallest, range.now, range.largest) {
        let new = NewScale {
            header: header::<NewScale>(SET_SCALE, source),
            step,
        };
        // SAFETY: as above.
        let code = unsafe { DisplayConfigSetDeviceInfo(&new.header) };
        WIN32_ERROR(code as u32).ok()?;
    }
    Ok(())
}

/// Makes `name` the main screen, unless that was done before with the same `monitors`.
pub fn make_main(name: &str, monitors: &[String]) -> Result<()> {
    let mut monitors = monitors.to_vec();
    monitors.sort();
    let set = HSTRING::from(monitors.join(" "));
    // SAFETY: only asks whether the value exists.
    let known = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            ARRANGED,
            &set,
            RRF_RT_REG_DWORD,
            None,
            None,
            None,
        )
    };
    if known.is_ok() {
        return Ok(());
    }
    let mut config = Config::now()?;
    let to = config.origin(name).context("the screen is gone")?;
    // The main screen is where the coordinates begin.
    for mode in &mut config.modes {
        if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            // SAFETY: the type says which part is valid.
            let position = unsafe { &mut mode.Anonymous.sourceMode.position };
            position.x -= to.x;
            position.y -= to.y;
        }
    }
    // SAFETY: what Windows said itself, only moved.
    unsafe {
        let code = SetDisplayConfig(
            Some(&config.paths),
            Some(&config.modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        );
        WIN32_ERROR(code as u32).ok()?;
        let done = 1u32;
        let done = Some(std::ptr::from_ref(&done).cast());
        RegSetKeyValueW(HKEY_CURRENT_USER, ARRANGED, &set, REG_DWORD.0, done, 4).ok()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_text_size_is_chosen() {
        // 150 % is recommended, up to 250 % is possible.
        let step = |percent, now| step_for(percent, -2, now, 4);
        assert_eq!(step(175, 0), Some(1));
        assert_eq!(step(175, 1), None);
        assert_eq!(step(150, 1), Some(0));
        assert_eq!(step(50, 0), Some(-2));
        assert_eq!(step(400, 0), Some(4));
        assert_eq!(step(210, 0), Some(2));
    }

    #[test]
    fn unexpected_answers_change_nothing() {
        assert_eq!(step_for(175, 3, 3, 5), None);
        assert_eq!(step_for(175, -40, 0, 5), None);
        assert_eq!(step_for(175, -2, 9, 4), None);
        assert_eq!(step_for(175, 0, 0, -1), None);
    }
}
