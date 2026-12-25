//! Windows: SendInput for everything, also for text in any script.

mod clipboard;
mod text_fields;

pub use clipboard::{ClipboardBridge, ClipboardError};
pub use text_fields::TextFields;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use pane_proto::{ControlMessage, MouseButton};
use pane_secure_desktop::{Hands, is_release, needs_hands};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::EM_REPLACESEL;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, SM_SWAPBUTTON, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
};
use windows::core::HSTRING;

use crate::pointer::{InputTarget, PointerOutputMapping};

const BUTTONS: MOUSE_EVENT_FLAGS = MOUSE_EVENT_FLAGS(
    MOUSEEVENTF_LEFTDOWN.0
        | MOUSEEVENTF_RIGHTDOWN.0
        | MOUSEEVENTF_MIDDLEDOWN.0
        | MOUSEEVENTF_XDOWN.0
        | MOUSEEVENTF_LEFTUP.0
        | MOUSEEVENTF_RIGHTUP.0
        | MOUSEEVENTF_MIDDLEUP.0
        | MOUSEEVENTF_XUP.0,
);

/// Keys left and right of the caret are pressed at most this often for one deletion.
const MAX_DELETE_KEYS: u32 = 512;

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("Windows refused the input, probably because a program with more rights is in front")]
    Refused,
}

/// Mouse and keyboard of the signed-in user.
pub struct InputBackend {
    mapping: Option<PointerOutputMapping>,
    last_pointer_seq: u64,
    keys: BTreeSet<u16>,
    buttons: Vec<MouseButton>,
    last_key: Option<Instant>,
    /// For the lock screen and programs with more rights.
    hands: Hands,
    /// Whether the last input went through them.
    helped: bool,
}

impl InputBackend {
    pub fn open(target: &InputTarget) -> Result<Self, InputError> {
        Ok(Self {
            mapping: target.mapping,
            last_pointer_seq: 0,
            keys: BTreeSet::new(),
            buttons: Vec::new(),
            last_key: None,
            hands: Hands::default(),
            helped: false,
        })
    }

    fn move_to(&self, x: u16, y: u16) -> INPUT {
        let (x, y) = self.mapping.map_or((x, y), |m| m.map_norm(x, y));
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        mouse(i32::from(x), i32::from(y), 0, flags)
    }

    pub fn handle_pointer_move(&mut self, seq: u64, x: u16, y: u16) -> Result<(), InputError> {
        if seq != 0 && seq < self.last_pointer_seq {
            return Ok(());
        }
        self.last_pointer_seq = seq;
        self.send(&[self.move_to(x, y)])
    }

    pub fn handle_control_message(&mut self, msg: &ControlMessage) -> Result<bool, InputError> {
        match *msg {
            ControlMessage::PointerButton {
                seq,
                norm_x,
                norm_y,
                button,
                pressed,
            } => {
                self.last_pointer_seq = self.last_pointer_seq.max(seq);
                self.buttons.retain(|held| *held != button);
                if pressed {
                    self.buttons.push(button);
                }
                // In one go, so nothing can move the pointer in between.
                // Whatever is under the pointer decides who may click there.
                self.send(&[self.move_to(norm_x, norm_y)])?;
                self.send(&[self.move_to(norm_x, norm_y), click(button, pressed)])?;
            }
            ControlMessage::Scroll { dx_120, dy_120, .. } => {
                let mut wheels = Vec::with_capacity(2);
                if dy_120 != 0 {
                    wheels.push(mouse(0, 0, dy_120, MOUSEEVENTF_WHEEL));
                }
                if dx_120 != 0 {
                    // Fingers push the page, wheels move the view.
                    wheels.push(mouse(0, 0, -dx_120, MOUSEEVENTF_HWHEEL));
                }
                self.send(&wheels)?;
            }
            ControlMessage::Key {
                evdev_code,
                pressed,
                ..
            } => {
                if pressed {
                    self.keys.insert(evdev_code);
                } else {
                    self.keys.remove(&evdev_code);
                }
                self.last_key = Some(Instant::now());
                if let Some(input) = key(evdev_code, pressed) {
                    self.send(&[input])?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Any character, whatever the keyboard layout.
    pub fn type_text(&mut self, text: &str) -> Result<(), InputError> {
        if let Some(field) = hasty_field() {
            // It would get ahead of keys that are still on their way.
            let since = self.last_key.map_or(SETTLE, |at| at.elapsed());
            std::thread::sleep(SETTLE.saturating_sub(since));
            return insert(field, text);
        }
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for c in text.chars() {
            character(&mut inputs, c);
        }
        self.send(&inputs)
    }

    pub fn delete_surrounding(&mut self, before: u32, after: u32) -> Result<(), InputError> {
        self.last_key = Some(Instant::now());
        let mut inputs = Vec::new();
        for _ in 0..before.min(MAX_DELETE_KEYS) {
            tap(&mut inputs, KEY_BACKSPACE);
        }
        for _ in 0..after.min(MAX_DELETE_KEYS) {
            tap(&mut inputs, KEY_DELETE);
        }
        self.send(&inputs)
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        let inputs = self.releases();
        self.keys.clear();
        self.buttons.clear();
        self.send(&inputs)
    }

    /// What lets go of everything that is held.
    fn releases(&self) -> Vec<INPUT> {
        let keys = self.keys.iter().filter_map(|c| key(*c, false));
        keys.chain(self.buttons.iter().map(|b| click(*b, false)))
            .collect()
    }

    /// Sends it to where it can be received.
    fn send(&mut self, inputs: &[INPUT]) -> Result<(), InputError> {
        if inputs.is_empty() {
            return Ok(());
        }
        // SAFETY: the type says which one it is.
        let mouse = unsafe {
            let wheel = MOUSEEVENTF_WHEEL | MOUSEEVENTF_HWHEEL;
            inputs.iter().any(|i| {
                i.r#type == INPUT_MOUSE
                    && (i.Anonymous.mi.dwFlags & (wheel | BUTTONS)) != MOUSE_EVENT_FLAGS(0)
            })
        };
        let helped = needs_hands(mouse);
        if helped != self.helped {
            // Enter pressed on a prompt closes it, and is let go when the desktop is back. No key may
            // stay down on the side that does not hear of that.
            let mut ups = self.releases();
            ups.extend(inputs.iter().filter(|i| is_release(i)));
            if !ups.is_empty() {
                let _ = self.pass(&ups);
            }
            self.helped = helped;
        }
        self.pass(inputs)
    }

    fn pass(&mut self, inputs: &[INPUT]) -> Result<(), InputError> {
        if self.helped && self.hands.send(inputs) {
            return Ok(());
        }
        send(inputs)
    }
}

impl Drop for InputBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// How long pressed keys may take to arrive before text is put in directly.
const SETTLE: Duration = Duration::from_millis(60);

/// The text field of Notepad since Windows 11 reads keys late and then mixes them up when they come
/// fast ("aaa" for "abc", "1" for "!"). It gets text directly. Returns it if it has the focus.
fn hasty_field() -> Option<HWND> {
    // SAFETY: plain queries. Windows that are gone meanwhile are answered with nothing.
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(thread, &mut info).ok()?;
        let mut name = [0; 32];
        let len = GetClassNameW(info.hwndFocus, &mut name);
        let hasty = String::from_utf16_lossy(&name[..len.max(0) as usize]) == "RichEditD2DPT";
        hasty.then_some(info.hwndFocus)
    }
}

/// Replaces what is selected in `field`, and waits until that is done.
fn insert(field: HWND, text: &str) -> Result<(), InputError> {
    let text = HSTRING::from(text.replace("\r\n", "\n").replace('\n', "\r"));
    let can_undo = WPARAM(1);
    // SAFETY: Windows copies the text to the other program, and it lives until that is done.
    let done = unsafe {
        SendMessageTimeoutW(
            field,
            EM_REPLACESEL,
            can_undo,
            LPARAM(text.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1000,
            None,
        )
    };
    if done.0 == 0 {
        return Err(InputError::Refused);
    }
    Ok(())
}

fn character(inputs: &mut Vec<INPUT>, c: char) {
    match c {
        '\r' => {}
        '\n' => tap(inputs, KEY_ENTER),
        '\t' => tap(inputs, KEY_TAB),
        c => {
            for unit in c.encode_utf16(&mut [0; 2]) {
                for up in [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP] {
                    inputs.push(keyboard(*unit, KEYEVENTF_UNICODE | up));
                }
            }
        }
    }
}

const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_ENTER: u16 = 28;
const KEY_DELETE: u16 = 111;

/// Linux key codes to what PC keyboards send, and whether that has a prefix.
fn scancode(evdev: u16) -> Option<(u16, bool)> {
    Some(match evdev {
        // Both began as the same list.
        1..=83 | 86..=88 => (evdev, false),
        96 => (0x1c, true),  // Enter on the keypad
        97 => (0x1d, true),  // right Ctrl
        98 => (0x35, true),  // / on the keypad
        99 => (0x37, true),  // Print
        100 => (0x38, true), // AltGr
        102 => (0x47, true), // Home
        103 => (0x48, true), // Up
        104 => (0x49, true), // Page up
        105 => (0x4b, true), // Left
        106 => (0x4d, true), // Right
        107 => (0x4f, true), // End
        108 => (0x50, true), // Down
        109 => (0x51, true), // Page down
        110 => (0x52, true), // Insert
        KEY_DELETE => (0x53, true),
        113 => (0x20, true),                      // Mute
        114 => (0x2e, true),                      // Volume down
        115 => (0x30, true),                      // Volume up
        125 => (0x5b, true),                      // left Windows
        126 => (0x5c, true),                      // right Windows
        127 => (0x5d, true),                      // Menu
        158 => (0x6a, true),                      // Back
        159 => (0x69, true),                      // Forward
        163 => (0x19, true),                      // Next track
        164 => (0x22, true),                      // Play and pause
        165 => (0x10, true),                      // Previous track
        183..=193 => (evdev - 183 + 0x64, false), // F13 to F23
        194 => (0x76, false),                     // F24
        _ => return None,
    })
}

fn key(evdev: u16, pressed: bool) -> Option<INPUT> {
    let (code, prefix) = scancode(evdev)?;
    let mut flags = KEYEVENTF_SCANCODE;
    if prefix {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    Some(keyboard(code, flags))
}

fn tap(inputs: &mut Vec<INPUT>, evdev: u16) {
    inputs.extend([true, false].into_iter().filter_map(|on| key(evdev, on)));
}

fn keyboard(code: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: code,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn click(button: MouseButton, pressed: bool) -> INPUT {
    // SAFETY: only reads a setting.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    // For people who use the mouse with the left hand, Windows swaps them once more.
    let button = match button {
        MouseButton::Left if swapped => MouseButton::Right,
        MouseButton::Right if swapped => MouseButton::Left,
        other => other,
    };
    let (down, up, data) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    mouse(0, 0, data, if pressed { down } else { up })
}

fn send(inputs: &[INPUT]) -> Result<(), InputError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: the size is that of the elements.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(InputError::Refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_translate() {
        assert_eq!(scancode(30), Some((0x1e, false)), "A");
        assert_eq!(scancode(88), Some((0x58, false)), "F12");
        assert_eq!(scancode(103), Some((0x48, true)), "Up");
        assert_eq!(scancode(193), Some((0x6e, false)), "F23");
        assert_eq!(scancode(700), None);
    }
}
