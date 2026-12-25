//! What the daemon and the helper say to each other.

use std::collections::BTreeSet;

use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::core::{PCWSTR, w};

pub const PIPE: &str = r"\\.\pipe\pane-secure-desktop";

/// What the daemon may do with it: read and write, but not what `GENERIC_WRITE` also stands for, which
/// is to add an end of its own under the same name.
pub const PIPE_RIGHTS: u32 = 0x0012_019b;
/// The system may do everything, administrators and whoever sits at this PC have those rights.
pub const PIPE_ACCESS: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;0x0012019b;;;BA)(A;;0x0012019b;;;IU)");

/// The first byte tells what the connection is for.
pub const HANDS: u8 = 1;
pub const EYES: u8 = 2;

/// Larger than any screen. Also keeps sizes far from overflowing.
pub const LARGEST: i32 = 16384;

/// Presses and moves that go together, at most. Longer texts take several.
pub const MOST: usize = 256;
const LEN: usize = 17;

/// Which desktop inputs are meant for. A password must not end up in a program because the PC was
/// unlocked meanwhile, so the helper drops what comes too late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Desk {
    /// The user's own.
    User = 0,
    /// The one for the password and for prompts.
    Apart = 1,
    /// The same, but only while the page for the password is in front: never a prompt.
    SignIn = 2,
}

const MOUSE_FLAGS: u32 = MOUSEEVENTF_MOVE.0
    | MOUSEEVENTF_ABSOLUTE.0
    | MOUSEEVENTF_VIRTUALDESK.0
    | MOUSEEVENTF_LEFTDOWN.0
    | MOUSEEVENTF_LEFTUP.0
    | MOUSEEVENTF_RIGHTDOWN.0
    | MOUSEEVENTF_RIGHTUP.0
    | MOUSEEVENTF_MIDDLEDOWN.0
    | MOUSEEVENTF_MIDDLEUP.0
    | MOUSEEVENTF_XDOWN.0
    | MOUSEEVENTF_XUP.0
    | MOUSEEVENTF_WHEEL.0
    | MOUSEEVENTF_HWHEEL.0;
const KEY_FLAGS: u32 =
    KEYEVENTF_SCANCODE.0 | KEYEVENTF_EXTENDEDKEY.0 | KEYEVENTF_KEYUP.0 | KEYEVENTF_UNICODE.0;

/// The number of inputs and where they belong.
pub const HEAD: usize = 3;

/// The head, then each of the inputs.
pub fn pack(desk: Desk, inputs: &[INPUT]) -> Vec<u8> {
    debug_assert!(inputs.len() <= MOST);
    let mut out = Vec::with_capacity(HEAD + inputs.len() * LEN);
    out.extend((inputs.len() as u16).to_le_bytes());
    out.push(desk as u8);
    for input in inputs {
        // SAFETY: the type says which one it is.
        let (kind, [a, b, c, flags]) = unsafe {
            if input.r#type == INPUT_MOUSE {
                let m = input.Anonymous.mi;
                (0, [m.dx as u32, m.dy as u32, m.mouseData, m.dwFlags.0])
            } else {
                let k = input.Anonymous.ki;
                (1, [u32::from(k.wScan), 0, 0, k.dwFlags.0])
            }
        };
        out.push(kind);
        for n in [a, b, c, flags] {
            out.extend(n.to_le_bytes());
        }
    }
    out
}

/// Where the inputs belong and how many bytes follow, unless that is nonsense.
pub fn head([a, b, desk]: [u8; HEAD]) -> Option<(Desk, usize)> {
    let count = usize::from(u16::from_le_bytes([a, b]));
    let desk = match desk {
        0 => Desk::User,
        1 => Desk::Apart,
        2 => Desk::SignIn,
        _ => return None,
    };
    (1..=MOST).contains(&count).then_some((desk, count * LEN))
}

/// Only what `pack` makes: anything else in there is an attempt to break something.
pub fn unpack(data: &[u8]) -> Option<Vec<INPUT>> {
    if !data.len().is_multiple_of(LEN) {
        return None;
    }
    data.as_chunks::<LEN>()
        .0
        .iter()
        .map(|one| {
            let n = |i: usize| u32::from_le_bytes(one[1 + i * 4..][..4].try_into().unwrap());
            let flags = n(3);
            match one[0] {
                0 if flags & !MOUSE_FLAGS == 0 => Some(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: n(0) as i32,
                            dy: n(1) as i32,
                            mouseData: n(2),
                            dwFlags: MOUSE_EVENT_FLAGS(flags),
                            ..Default::default()
                        },
                    },
                }),
                1 if flags & !KEY_FLAGS == 0 => Some(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wScan: u16::try_from(n(0)).ok()?,
                            dwFlags: KEYBD_EVENT_FLAGS(flags),
                            ..Default::default()
                        },
                    },
                }),
                _ => None,
            }
        })
        .collect()
}

const DOWNS: u32 = MOUSEEVENTF_LEFTDOWN.0
    | MOUSEEVENTF_RIGHTDOWN.0
    | MOUSEEVENTF_MIDDLEDOWN.0
    | MOUSEEVENTF_XDOWN.0;

/// Only moves the pointer.
pub fn is_move(input: &INPUT) -> bool {
    let moves = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    // SAFETY: the type says which one it is.
    input.r#type == INPUT_MOUSE && unsafe { input.Anonymous.mi.dwFlags.0 } & !moves.0 == 0
}

/// Keys and buttons that are held down, by what lets go of them.
#[derive(Default, Clone)]
pub struct Held(BTreeSet<Vec<u8>>);

impl Held {
    pub fn note(&mut self, inputs: &[INPUT]) {
        for input in inputs {
            let mut up = *input;
            // SAFETY: the type says which one it is.
            let pressed = unsafe {
                if input.r#type == INPUT_MOUSE {
                    let flags = input.Anonymous.mi.dwFlags.0;
                    // Letting go is always the next bit.
                    let ups = flags & (DOWNS << 1) | (flags & DOWNS) << 1;
                    if ups == 0 {
                        continue;
                    }
                    up.Anonymous.mi.dx = 0;
                    up.Anonymous.mi.dy = 0;
                    up.Anonymous.mi.dwFlags = MOUSE_EVENT_FLAGS(ups);
                    flags & DOWNS != 0
                } else {
                    let flags = input.Anonymous.ki.dwFlags;
                    up.Anonymous.ki.dwFlags = flags | KEYEVENTF_KEYUP;
                    !flags.contains(KEYEVENTF_KEYUP)
                }
            };
            let up = pack(Desk::User, &[up]).split_off(HEAD);
            if pressed {
                self.0.insert(up);
            } else {
                self.0.remove(&up);
            }
        }
    }

    /// Adds what `release` of another one returned.
    pub fn hold(&mut self, ups: &[INPUT]) {
        let packed = ups
            .iter()
            .map(|up| pack(Desk::User, &[*up]).split_off(HEAD));
        self.0.extend(packed);
    }

    /// What lets go of all of them.
    pub fn release(&mut self) -> Vec<INPUT> {
        let all: Vec<u8> = std::mem::take(&mut self.0).into_iter().flatten().collect();
        unpack(&all).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    /// The user's own desktop is in front, which needs no help.
    Gone = 0,
    Locked = 1,
    Prompt = 2,
}

/// The answer to every request for a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub state: State,
    /// Whether the picture could be taken. Fails for a moment while the desktop changes.
    pub seen: bool,
    /// Rows that changed: the first, and the one after the last.
    pub rows: (u32, u32),
    pub pointer: Option<(i32, i32)>,
}

pub const LOOK_LEN: usize = 18;

impl Look {
    pub fn pack(&self) -> [u8; LOOK_LEN] {
        let mut out = [0; LOOK_LEN];
        out[0] = self.state as u8;
        out[1] = u8::from(self.pointer.is_some()) | u8::from(self.seen) << 1;
        let (x, y) = self.pointer.unwrap_or_default();
        let numbers = [self.rows.0, self.rows.1, x as u32, y as u32];
        for (to, n) in out[2..].as_chunks_mut::<4>().0.iter_mut().zip(numbers) {
            to.copy_from_slice(&n.to_le_bytes());
        }
        out
    }

    pub fn unpack(data: &[u8; LOOK_LEN]) -> Option<Self> {
        let n = |i: usize| u32::from_le_bytes(data[2 + i * 4..][..4].try_into().unwrap());
        Some(Self {
            state: match data[0] {
                0 => State::Gone,
                1 => State::Locked,
                2 => State::Prompt,
                _ => return None,
            },
            seen: data[1] & 2 != 0,
            rows: (n(0), n(1)),
            pointer: (data[1] & 1 != 0).then_some((n(2) as i32, n(3) as i32)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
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

    #[test]
    fn inputs_arrive_as_they_were() {
        let click = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: -5,
                    dy: 65535,
                    mouseData: -120i32 as u32,
                    dwFlags: MOUSEEVENTF_LEFTUP | MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        };
        let packed = pack(Desk::Apart, &[click, key(0x263a, KEYEVENTF_UNICODE)]);
        let (desk, len) = head(packed[..HEAD].try_into().unwrap()).unwrap();
        assert_eq!((desk, len), (Desk::Apart, packed.len() - HEAD));
        let back = unpack(&packed[HEAD..]).unwrap();
        assert_eq!(pack(Desk::Apart, &back), packed);
        assert!(!is_move(&back[0]) && !is_move(&back[1]));
    }

    #[test]
    fn nonsense_is_refused() {
        assert_eq!(head([0, 0, 0]), None);
        assert_eq!(head([1, 0, 3]), None);
        let [a, b] = (MOST as u16 + 1).to_le_bytes();
        assert_eq!(head([a, b, 0]), None);
        assert!(unpack(&[0; LEN - 1]).is_none());
        let good = pack(Desk::User, &[key(30, KEYEVENTF_SCANCODE)]);
        for (at, value) in [(0, 2), (4, 1), (14, 0xff)] {
            let mut bad = good[HEAD..].to_vec();
            bad[at] = value;
            assert!(unpack(&bad).is_none(), "{at}");
        }
    }

    #[test]
    fn knows_what_is_held() {
        let button = |flags, x| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: x,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let mut held = Held::default();
        held.note(&[
            button(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 5),
            button(MOUSEEVENTF_LEFTDOWN, 5),
            button(MOUSEEVENTF_RIGHTDOWN, 0),
            button(MOUSEEVENTF_LEFTUP, 9),
            key(30, KEYEVENTF_SCANCODE),
            key(42, KEYEVENTF_SCANCODE),
            key(30, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
            key(29, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
        ]);
        let ups = held.release();
        let expected = [
            button(MOUSEEVENTF_RIGHTUP, 0),
            key(42, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
        ];
        assert_eq!(pack(Desk::User, &ups), pack(Desk::User, &expected));
        assert!(held.release().is_empty());
    }

    #[test]
    fn looks_arrive_as_they_were() {
        let look = Look {
            state: State::Prompt,
            seen: true,
            rows: (3, 900),
            pointer: Some((-7, 12)),
        };
        assert_eq!(Look::unpack(&look.pack()), Some(look));
        assert_eq!(Look::unpack(&[9; LOOK_LEN]), None);
    }
}
