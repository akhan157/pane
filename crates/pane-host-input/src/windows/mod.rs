//! Windows: SendInput for everything, also for text in any script.

mod clipboard;
mod text_fields;

pub use clipboard::{ClipboardBridge, ClipboardError};
pub use text_fields::TextFields;

use std::time::{Duration, Instant};

use pane_proto::{ControlMessage, MouseButton};
use pane_secure_desktop::{Desk, Hands, Held, Shown, is_above, is_apart, shown};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::EM_REPLACESEL;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, SM_SWAPBUTTON, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
};
use windows::core::HSTRING;

use crate::pointer::{InputTarget, PointerOutputMapping};

/// Everything but moving the pointer is for what is under it.
const CLICKS: u32 = !(MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0);

/// Keys left and right of the caret are pressed at most this often for one deletion.
const MAX_DELETE_KEYS: u32 = 512;

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("Windows refused the input, probably because a program with more rights is in front")]
    Refused,
}

/// Where input goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Programs with the same rights, directly.
    Own,
    /// Programs with more rights, through the helper.
    Above,
    /// Prompts, which have a desktop of their own. Also through it.
    Apart,
    /// The page for the password, on the same desktop. Never a prompt.
    SignIn,
}

impl Side {
    fn is_apart(self) -> bool {
        matches!(self, Self::Apart | Self::SignIn)
    }
}

/// Mouse and keyboard of the signed-in user.
pub struct InputBackend {
    mapping: Option<PointerOutputMapping>,
    last_pointer_seq: u64,
    held: Held,
    buttons: Vec<MouseButton>,
    /// Who got the first of `buttons`. Whoever that is also gets the rest of the drag.
    drag: Side,
    last_key: Option<Instant>,
    /// For the lock screen and programs with more rights.
    hands: Hands,
    /// Whether the last input went to the desktop that is apart.
    apart: bool,
    /// What was held when the user's desktop and the one apart were left. They did not hear that it was
    /// let go, so they are told when they are back.
    owed: [Held; 2],
}

impl InputBackend {
    pub fn open(target: &InputTarget) -> Result<Self, InputError> {
        Ok(Self {
            mapping: target.mapping,
            last_pointer_seq: 0,
            held: Held::default(),
            buttons: Vec::new(),
            drag: Side::Own,
            last_key: None,
            hands: Hands::default(),
            apart: false,
            owed: Default::default(),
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
                // Whatever is under the pointer decides who may click there.
                self.send(&[self.move_to(norm_x, norm_y)])?;
                let side = self.side(true);
                // In one go, so nothing can move the pointer in between.
                let sent = self.send_to(
                    side,
                    &[self.move_to(norm_x, norm_y), click(button, pressed)],
                );
                self.buttons.retain(|held| *held != button);
                if pressed {
                    if self.buttons.is_empty() {
                        self.drag = side;
                    }
                    self.buttons.push(button);
                }
                sent?;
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
    /// `generation` is that of the field it was written for.
    pub fn type_text(&mut self, text: &str, generation: u32) -> Result<(), InputError> {
        let Some(side) = self.side_of_text(generation) else {
            return Ok(());
        };
        if side == Side::Own
            && let Some(field) = hasty_field()
        {
            // It would get ahead of keys that are still on their way.
            let since = self.last_key.map_or(SETTLE, |at| at.elapsed());
            std::thread::sleep(SETTLE.saturating_sub(since));
            return insert(field, text);
        }
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for c in text.chars() {
            character(&mut inputs, c);
        }
        self.send_to(side, &inputs)
    }

    pub fn delete_surrounding(
        &mut self,
        before: u32,
        after: u32,
        generation: u32,
    ) -> Result<(), InputError> {
        let Some(side) = self.side_of_text(generation) else {
            return Ok(());
        };
        self.last_key = Some(Instant::now());
        let mut inputs = Vec::new();
        for _ in 0..before.min(MAX_DELETE_KEYS) {
            tap(&mut inputs, KEY_BACKSPACE);
        }
        for _ in 0..after.min(MAX_DELETE_KEYS) {
            tap(&mut inputs, KEY_DELETE);
        }
        self.send_to(side, &inputs)
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        let side = self.side(false);
        // First, as what is held has to be remembered for the desktop that was left.
        self.turn_to(side);
        let ups = self.held.release();
        self.buttons.clear();
        self.pass(side, &ups)
    }

    /// Who has to get text. That is settled by what it was written for, never by what is in front now:
    /// a password must not end up in a program. `None` if that is not in front any more.
    fn side_of_text(&self, generation: u32) -> Option<Side> {
        let side = match (text_fields::written_for(generation)?, self.side(false)) {
            // The helper drops it if the page is gone. Nobody looks again on this side.
            (Shown::Lock, _) => Side::SignIn,
            (Shown::Prompt, _) => Side::Apart,
            (Shown::Desktop, side) if side.is_apart() => return None,
            (Shown::Desktop, side) => side,
        };
        Some(side)
    }

    /// Who has to get input now. `click` if it is for what is under the pointer.
    fn side(&self, click: bool) -> Side {
        if is_apart() {
            match shown() {
                Shown::Lock => Side::SignIn,
                _ => Side::Apart,
            }
        } else if !self.buttons.is_empty() && !self.drag.is_apart() {
            self.drag
        } else if is_above(click) {
            Side::Above
        } else {
            Side::Own
        }
    }

    /// Sends it to where it can be received.
    fn send(&mut self, inputs: &[INPUT]) -> Result<(), InputError> {
        // SAFETY: the type says which one it is.
        let click = inputs
            .iter()
            .any(|i| unsafe { i.r#type == INPUT_MOUSE && i.Anonymous.mi.dwFlags.0 & CLICKS != 0 });
        self.send_to(self.side(click), inputs)
    }

    fn send_to(&mut self, side: Side, inputs: &[INPUT]) -> Result<(), InputError> {
        if inputs.is_empty() {
            return Ok(());
        }
        self.turn_to(side);
        self.held.note(inputs);
        self.pass(side, inputs)
    }

    fn turn_to(&mut self, side: Side) {
        let apart = side.is_apart();
        if apart != self.apart {
            // Enter pressed on a prompt closes it, and is let go when the other desktop is back.
            let ups = self.held.clone().release();
            self.owed[usize::from(self.apart)].hold(&ups);
            self.apart = apart;
            let ups = self.owed[usize::from(apart)].release();
            if self.pass(side, &ups).is_err() {
                self.owed[usize::from(apart)].hold(&ups);
            }
        }
    }

    /// What is meant for the helper goes nowhere else, even if it cannot be reached: it may be a
    /// password.
    fn pass(&mut self, side: Side, inputs: &[INPUT]) -> Result<(), InputError> {
        let sent = match side {
            Side::Own => return send(inputs),
            Side::Above => self.hands.send(Desk::User, inputs),
            Side::SignIn => self.hands.send(Desk::SignIn, inputs),
            Side::Apart => self.hands.send(Desk::Apart, inputs),
        };
        sent.then_some(()).ok_or(InputError::Refused)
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
