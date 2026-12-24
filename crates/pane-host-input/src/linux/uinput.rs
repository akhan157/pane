//! Linux `/dev/uinput` virtual input devices (absolute pointer, multitouch
//! touchpad with `INPUT_PROP_POINTER`, and full evdev keyboard).
//!
//! Designed to operate without root privileges when `/dev/uinput` is `rw` for
//! the current user (e.g., via `uaccess` or `input` group).

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::time::{SystemTime, UNIX_EPOCH};

use pane_proto::{ControlMessage, MouseButton};
use thiserror::Error;
use tracing::{debug, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::pointer::{ABS_MAX, PointerOutputMapping};

pub const TOUCHPAD_MAX_X: i32 = 4096;
pub const TOUCHPAD_MAX_Y: i32 = 4096;
const TOUCHPAD_RESOLUTION: i32 = 40; // units/mm -> ~102 mm virtual pad for libinput
const TOUCHPAD_MAX_SLOTS: usize = 5;

// Linux input event types & codes (from <linux/input-event-codes.h>)
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;

pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0b;
pub const REL_HWHEEL_HI_RES: u16 = 0x0c;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TOOL_TYPE: u16 = 0x37;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

pub const BTN_TOOL_FINGER: u16 = 0x145;
pub const BTN_TOUCH: u16 = 0x14a;
pub const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
pub const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
pub const BTN_TOOL_QUADTAP: u16 = 0x14f;

pub const KEY_MAX: u16 = 0x2ff;

// Common Linux evdev keyboard keycodes (from <linux/input-event-codes.h>)
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_5: u16 = 6;
const KEY_6: u16 = 7;
const KEY_7: u16 = 8;
const KEY_8: u16 = 9;
const KEY_9: u16 = 10;
const KEY_0: u16 = 11;
const KEY_MINUS: u16 = 12;
const KEY_EQUAL: u16 = 13;
pub(crate) const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_W: u16 = 17;
const KEY_E: u16 = 18;
const KEY_R: u16 = 19;
const KEY_T: u16 = 20;
const KEY_Y: u16 = 21;
const KEY_U: u16 = 22;
const KEY_I: u16 = 23;
const KEY_O: u16 = 24;
const KEY_P: u16 = 25;
const KEY_LEFTBRACE: u16 = 26;
const KEY_RIGHTBRACE: u16 = 27;
const KEY_ENTER: u16 = 28;
const KEY_A: u16 = 30;
const KEY_S: u16 = 31;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_G: u16 = 34;
const KEY_H: u16 = 35;
const KEY_J: u16 = 36;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_SEMICOLON: u16 = 39;
const KEY_APOSTROPHE: u16 = 40;
const KEY_GRAVE: u16 = 41;
pub(crate) const KEY_LEFTSHIFT: u16 = 42;
const KEY_BACKSLASH: u16 = 43;
const KEY_Z: u16 = 44;
const KEY_X: u16 = 45;
const KEY_C: u16 = 46;
pub(crate) const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_N: u16 = 49;
const KEY_M: u16 = 50;
const KEY_COMMA: u16 = 51;
const KEY_DOT: u16 = 52;
const KEY_SLASH: u16 = 53;
const KEY_SPACE: u16 = 57;
pub(crate) const KEY_DELETE: u16 = 111;

pub(crate) const MAX_DELETE_SURROUNDING_KEYS: u32 = 64;
const TOUCHPAD_TAP_CANCEL_UNITS: i32 = 60; // > libinput 1.3 mm tap move threshold (52 units @ 40/mm)

const INPUT_PROP_POINTER: libc::c_int = 0x00;
const BUS_VIRTUAL: u16 = 0x06;
const UINPUT_MAX_NAME_SIZE: usize = 80;

// Linux uinput ioctl numbers (x86_64 / standard asm-generic _IO/_IOW encoding)
const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    ((dir as libc::c_ulong) << 30)
        | ((size as libc::c_ulong) << 16)
        | ((ty as libc::c_ulong) << 8)
        | (nr as libc::c_ulong)
}
const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;

const UINPUT_IOCTL_BASE: u8 = b'U';
const UI_DEV_CREATE: libc::c_ulong = ioc(IOC_NONE, UINPUT_IOCTL_BASE, 1, 0);
const UI_DEV_DESTROY: libc::c_ulong = ioc(IOC_NONE, UINPUT_IOCTL_BASE, 2, 0);
const UI_DEV_SETUP: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    3,
    std::mem::size_of::<UinputSetup>(),
);
const UI_ABS_SETUP: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    4,
    std::mem::size_of::<UinputAbsSetup>(),
);
const UI_SET_EVBIT: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    100,
    std::mem::size_of::<libc::c_int>(),
);
const UI_SET_KEYBIT: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    101,
    std::mem::size_of::<libc::c_int>(),
);
const UI_SET_RELBIT: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    102,
    std::mem::size_of::<libc::c_int>(),
);
const UI_SET_ABSBIT: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    103,
    std::mem::size_of::<libc::c_int>(),
);
const UI_SET_PROPBIT: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    110,
    std::mem::size_of::<libc::c_int>(),
);

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputSetup {
    id: InputId,
    name: [u8; UINPUT_MAX_NAME_SIZE],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputAbsSetup {
    code: u16,
    absinfo: InputAbsinfo,
}

/// Raw Linux `struct input_event` payload without timestamp, used for testing
/// and emitting cleanly onto `/dev/uinput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawInputEvent {
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

impl RawInputEvent {
    pub const fn new(type_: u16, code: u16, value: i32) -> Self {
        Self { type_, code, value }
    }

    pub const fn syn_report() -> Self {
        Self::new(EV_SYN, SYN_REPORT, 0)
    }
}

#[derive(Debug, Error)]
pub enum InputError {
    #[error("failed to open /dev/uinput: {0}")]
    Open(io::Error),
    #[error("uinput ioctl `{op}` failed: {source}")]
    Ioctl {
        op: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("failed writing input events: {0}")]
    Write(#[from] io::Error),
    #[error("invalid touchpad slot {0} (max {TOUCHPAD_MAX_SLOTS})")]
    InvalidSlot(usize),
    #[error("invalid evdev keycode {0}")]
    InvalidKeycode(u16),
    #[error("wayland fake input error: {0}")]
    Wayland(String),
}

/// Sink abstraction allowing real `/dev/uinput` kernel devices and in-memory
/// mock sinks for deterministic unit tests.
pub(crate) trait EventSink: Send {
    fn write_events(&mut self, events: &[RawInputEvent]) -> Result<(), InputError>;
}

struct UinputDevice {
    file: File,
    created: bool,
}

impl UinputDevice {
    fn open() -> Result<Self, InputError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .map_err(InputError::Open)?;
        Ok(Self {
            file,
            created: false,
        })
    }

    fn ioctl_int(
        &self,
        request: libc::c_ulong,
        val: libc::c_int,
        op: &'static str,
    ) -> Result<(), InputError> {
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), request, val) };
        if rc < 0 {
            Err(InputError::Ioctl {
                op,
                source: io::Error::last_os_error(),
            })
        } else {
            Ok(())
        }
    }

    fn set_evbit(&self, bit: u16) -> Result<(), InputError> {
        self.ioctl_int(UI_SET_EVBIT, bit as libc::c_int, "UI_SET_EVBIT")
    }

    fn set_keybit(&self, bit: u16) -> Result<(), InputError> {
        self.ioctl_int(UI_SET_KEYBIT, bit as libc::c_int, "UI_SET_KEYBIT")
    }

    fn set_relbit(&self, bit: u16) -> Result<(), InputError> {
        self.ioctl_int(UI_SET_RELBIT, bit as libc::c_int, "UI_SET_RELBIT")
    }

    fn set_absbit(&self, bit: u16) -> Result<(), InputError> {
        self.ioctl_int(UI_SET_ABSBIT, bit as libc::c_int, "UI_SET_ABSBIT")
    }

    fn set_propbit(&self, prop: libc::c_int) -> Result<(), InputError> {
        self.ioctl_int(UI_SET_PROPBIT, prop, "UI_SET_PROPBIT")
    }

    fn setup_abs(
        &self,
        code: u16,
        minimum: i32,
        maximum: i32,
        resolution: i32,
    ) -> Result<(), InputError> {
        self.set_absbit(code)?;
        let abs = UinputAbsSetup {
            code,
            absinfo: InputAbsinfo {
                value: 0,
                minimum,
                maximum,
                fuzz: 0,
                flat: 0,
                resolution,
            },
        };
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_ABS_SETUP, &abs as *const _) };
        if rc < 0 {
            return Err(InputError::Ioctl {
                op: "UI_ABS_SETUP",
                source: io::Error::last_os_error(),
            });
        }
        Ok(())
    }

    fn dev_setup_and_create(&mut self, name: &str, product: u16) -> Result<(), InputError> {
        let mut name_buf = [0u8; UINPUT_MAX_NAME_SIZE];
        let bytes = name.as_bytes();
        let copy_len = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
        name_buf[..copy_len].copy_from_slice(&bytes[..copy_len]);

        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x5041, // "PA" (Pane)
                product,
                version: 1,
            },
            name: name_buf,
            ff_effects_max: 0,
        };
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_SETUP, &setup as *const _) };
        if rc < 0 {
            return Err(InputError::Ioctl {
                op: "UI_DEV_SETUP",
                source: io::Error::last_os_error(),
            });
        }
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_CREATE) };
        if rc < 0 {
            return Err(InputError::Ioctl {
                op: "UI_DEV_CREATE",
                source: io::Error::last_os_error(),
            });
        }
        self.created = true;
        Ok(())
    }
}

impl EventSink for UinputDevice {
    fn write_events(&mut self, events: &[RawInputEvent]) -> Result<(), InputError> {
        if events.is_empty() {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let tv_sec = now.as_secs() as libc::time_t;
        let tv_usec = now.subsec_micros() as libc::suseconds_t;

        let mut buf = Vec::with_capacity(events.len() * std::mem::size_of::<libc::input_event>());
        for ev in events {
            let raw = libc::input_event {
                time: libc::timeval { tv_sec, tv_usec },
                type_: ev.type_,
                code: ev.code,
                value: ev.value,
            };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw as *const libc::input_event).cast::<u8>(),
                    std::mem::size_of::<libc::input_event>(),
                )
            };
            buf.extend_from_slice(bytes);
        }
        self.file.write_all(&buf)?;
        Ok(())
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        if self.created {
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
            if rc < 0 {
                warn!("UI_DEV_DESTROY failed: {}", io::Error::last_os_error());
            }
        }
    }
}

pub fn mouse_button_to_evdev(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::Back => BTN_SIDE,
        MouseButton::Forward => BTN_EXTRA,
    }
}

#[derive(Default)]
struct XdgOutputEntry {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

struct OutputQueryState {
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    wl_outputs: Vec<wl_output::WlOutput>,
    entries: HashMap<ObjectId, XdgOutputEntry>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for OutputQueryState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "zxdg_output_manager_v1" if state.xdg_mgr.is_none() => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.xdg_mgr = Some(mgr);
                }
                "wl_output" => {
                    let out =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    state.wl_outputs.push(out);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for OutputQueryState {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for OutputQueryState {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for OutputQueryState {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let entry = state.entries.entry(proxy.id()).or_default();
        match event {
            zxdg_output_v1::Event::Name { name } => entry.name = name,
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                entry.x = x;
                entry.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                entry.width = width.max(0) as u32;
                entry.height = height.max(0) as u32;
            }
            _ => {}
        }
    }
}

/// Queries the live Wayland compositor (`zxdg_output_manager_v1`) to compute
/// the [`PointerOutputMapping`] for `target_output_name`.
pub fn query_wayland_output_mapping(
    target_output_name: &str,
) -> Result<Option<PointerOutputMapping>, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut queue = conn.new_event_queue::<OutputQueryState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = OutputQueryState {
        xdg_mgr: None,
        wl_outputs: Vec::new(),
        entries: HashMap::new(),
    };
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland registry roundtrip: {e}"))?;

    let Some(mgr) = state.xdg_mgr.clone() else {
        return Ok(None);
    };

    let mut xdg_outputs = Vec::with_capacity(state.wl_outputs.len());
    for out in &state.wl_outputs {
        let xdg = mgr.get_xdg_output(out, &qh, ());
        state.entries.insert(xdg.id(), XdgOutputEntry::default());
        xdg_outputs.push(xdg);
    }

    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland xdg_output roundtrip: {e}"))?;

    let logical: Vec<(String, i32, i32, u32, u32)> = state
        .entries
        .into_values()
        .map(|e| (e.name, e.x, e.y, e.width, e.height))
        .collect();

    for xdg in xdg_outputs {
        xdg.destroy();
    }
    mgr.destroy();

    Ok(PointerOutputMapping::from_logical_outputs(
        &logical,
        target_output_name,
    ))
}

/// X keysym that produces `ch`: Latin-1 maps directly, everything else through the Unicode range.
pub fn char_to_keysym(ch: char) -> u32 {
    match ch as u32 {
        c @ (0x20..=0x7e | 0xa0..=0xff) => c,
        c => 0x0100_0000 | c,
    }
}

/// Maps printable US ASCII characters (plus `\n`, `\r`, `\t`, `\x08`) to
/// `(evdev_keycode, needs_shift)` for Gboard/IME typing fallback when `pane-im`
/// is not enabled in KWin Virtual Keyboard settings.
pub fn ascii_to_evdev(ch: char) -> Option<(u16, bool)> {
    Some(match ch {
        'a' => (KEY_A, false),
        'b' => (KEY_B, false),
        'c' => (KEY_C, false),
        'd' => (KEY_D, false),
        'e' => (KEY_E, false),
        'f' => (KEY_F, false),
        'g' => (KEY_G, false),
        'h' => (KEY_H, false),
        'i' => (KEY_I, false),
        'j' => (KEY_J, false),
        'k' => (KEY_K, false),
        'l' => (KEY_L, false),
        'm' => (KEY_M, false),
        'n' => (KEY_N, false),
        'o' => (KEY_O, false),
        'p' => (KEY_P, false),
        'q' => (KEY_Q, false),
        'r' => (KEY_R, false),
        's' => (KEY_S, false),
        't' => (KEY_T, false),
        'u' => (KEY_U, false),
        'v' => (KEY_V, false),
        'w' => (KEY_W, false),
        'x' => (KEY_X, false),
        'y' => (KEY_Y, false),
        'z' => (KEY_Z, false),
        'A' => (KEY_A, true),
        'B' => (KEY_B, true),
        'C' => (KEY_C, true),
        'D' => (KEY_D, true),
        'E' => (KEY_E, true),
        'F' => (KEY_F, true),
        'G' => (KEY_G, true),
        'H' => (KEY_H, true),
        'I' => (KEY_I, true),
        'J' => (KEY_J, true),
        'K' => (KEY_K, true),
        'L' => (KEY_L, true),
        'M' => (KEY_M, true),
        'N' => (KEY_N, true),
        'O' => (KEY_O, true),
        'P' => (KEY_P, true),
        'Q' => (KEY_Q, true),
        'R' => (KEY_R, true),
        'S' => (KEY_S, true),
        'T' => (KEY_T, true),
        'U' => (KEY_U, true),
        'V' => (KEY_V, true),
        'W' => (KEY_W, true),
        'X' => (KEY_X, true),
        'Y' => (KEY_Y, true),
        'Z' => (KEY_Z, true),
        '1' => (KEY_1, false),
        '2' => (KEY_2, false),
        '3' => (KEY_3, false),
        '4' => (KEY_4, false),
        '5' => (KEY_5, false),
        '6' => (KEY_6, false),
        '7' => (KEY_7, false),
        '8' => (KEY_8, false),
        '9' => (KEY_9, false),
        '0' => (KEY_0, false),
        '!' => (KEY_1, true),
        '@' => (KEY_2, true),
        '#' => (KEY_3, true),
        '$' => (KEY_4, true),
        '%' => (KEY_5, true),
        '^' => (KEY_6, true),
        '&' => (KEY_7, true),
        '*' => (KEY_8, true),
        '(' => (KEY_9, true),
        ')' => (KEY_0, true),
        '-' => (KEY_MINUS, false),
        '_' => (KEY_MINUS, true),
        '=' => (KEY_EQUAL, false),
        '+' => (KEY_EQUAL, true),
        '[' => (KEY_LEFTBRACE, false),
        '{' => (KEY_LEFTBRACE, true),
        ']' => (KEY_RIGHTBRACE, false),
        '}' => (KEY_RIGHTBRACE, true),
        ';' => (KEY_SEMICOLON, false),
        ':' => (KEY_SEMICOLON, true),
        '\'' => (KEY_APOSTROPHE, false),
        '"' => (KEY_APOSTROPHE, true),
        '`' => (KEY_GRAVE, false),
        '~' => (KEY_GRAVE, true),
        '\\' => (KEY_BACKSLASH, false),
        '|' => (KEY_BACKSLASH, true),
        ',' => (KEY_COMMA, false),
        '<' => (KEY_COMMA, true),
        '.' => (KEY_DOT, false),
        '>' => (KEY_DOT, true),
        '/' => (KEY_SLASH, false),
        '?' => (KEY_SLASH, true),
        ' ' => (KEY_SPACE, false),
        '\t' => (KEY_TAB, false),
        '\n' | '\r' => (KEY_ENTER, false),
        '\x08' => (KEY_BACKSPACE, false),
        _ => return None,
    })
}

/// Absolute pointer (`ABS_X`/`ABS_Y` 0..65535 + buttons + hi-res scroll wheels).
pub struct VirtualPointer {
    sink: Box<dyn EventSink>,
    pressed_buttons: BTreeSet<u16>,
    last_abs: Option<(u16, u16)>,
    wheel_rem_x: i32,
    wheel_rem_y: i32,
}

impl VirtualPointer {
    pub fn open() -> Result<Self, InputError> {
        let mut dev = UinputDevice::open()?;
        dev.set_evbit(EV_SYN)?;
        dev.set_evbit(EV_KEY)?;
        dev.set_evbit(EV_ABS)?;
        dev.set_evbit(EV_REL)?;

        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            dev.set_keybit(btn)?;
        }
        for rel in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
            dev.set_relbit(rel)?;
        }
        dev.setup_abs(ABS_X, 0, ABS_MAX as i32, 100)?;
        dev.setup_abs(ABS_Y, 0, ABS_MAX as i32, 100)?;
        dev.dev_setup_and_create("Pane Virtual Absolute Pointer", 0x0001)?;

        debug!("created uinput absolute pointer (0..={ABS_MAX})");
        Ok(Self::from_sink(Box::new(dev)))
    }

    pub(crate) fn from_sink(sink: Box<dyn EventSink>) -> Self {
        Self {
            sink,
            pressed_buttons: BTreeSet::new(),
            last_abs: None,
            wheel_rem_x: 0,
            wheel_rem_y: 0,
        }
    }

    /// Move cursor to normalized `(0..=65535, 0..=65535)` desktop coordinates.
    pub fn move_abs(&mut self, norm_x: u16, norm_y: u16) -> Result<(), InputError> {
        self.last_abs = Some((norm_x, norm_y));
        self.sink.write_events(&[
            RawInputEvent::new(EV_ABS, ABS_X, norm_x as i32),
            RawInputEvent::new(EV_ABS, ABS_Y, norm_y as i32),
            RawInputEvent::syn_report(),
        ])
    }

    /// Always warps pointer to `(norm_x, norm_y)` BEFORE emitting button press
    /// or release so a dropped motion datagram or intervening physical mouse
    /// motion can never misplace a click.
    pub fn button(
        &mut self,
        norm_x: u16,
        norm_y: u16,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), InputError> {
        let code = mouse_button_to_evdev(button);
        if pressed {
            self.pressed_buttons.insert(code);
        } else {
            self.pressed_buttons.remove(&code);
        }

        // Linux `input_core` drops duplicate EV_ABS events whose value equals
        // this device's last reported value. If a physical mouse moved the
        // compositor cursor away since our last motion, a click at the same
        // (norm_x, norm_y) would otherwise not re-warp. Emit a 1-unit (~0.03 px)
        // sub-pixel nudge before the exact target coordinate to guarantee a warp.
        let mut events = Vec::with_capacity(8);
        if self.last_abs == Some((norm_x, norm_y)) {
            let nudge_x = if norm_x < ABS_MAX {
                norm_x + 1
            } else {
                norm_x - 1
            };
            events.push(RawInputEvent::new(EV_ABS, ABS_X, nudge_x as i32));
            events.push(RawInputEvent::syn_report());
        }
        self.last_abs = Some((norm_x, norm_y));

        events.extend_from_slice(&[
            RawInputEvent::new(EV_ABS, ABS_X, norm_x as i32),
            RawInputEvent::new(EV_ABS, ABS_Y, norm_y as i32),
            RawInputEvent::syn_report(),
            RawInputEvent::new(EV_KEY, code, i32::from(pressed)),
            RawInputEvent::syn_report(),
        ]);
        self.sink.write_events(&events)
    }

    /// Emit high-resolution continuous scroll deltas in 1/120th wheel notch units.
    ///
    /// Vertical `dy_120`: positive = scroll up, negative = scroll down.
    /// Horizontal `dx_120`: matches Android natural 2-finger pan (`dx_120 < 0`
    /// swiping fingers left scrolls content right -> positive `REL_HWHEEL_HI_RES`).
    pub fn scroll(&mut self, dx_120: i32, dy_120: i32) -> Result<(), InputError> {
        if dx_120 == 0 && dy_120 == 0 {
            return Ok(());
        }
        let mut events = Vec::with_capacity(5);
        if dy_120 != 0 {
            events.push(RawInputEvent::new(EV_REL, REL_WHEEL_HI_RES, dy_120));
            self.wheel_rem_y += dy_120;
            let notches = self.wheel_rem_y / 120;
            if notches != 0 {
                self.wheel_rem_y -= notches * 120;
                events.push(RawInputEvent::new(EV_REL, REL_WHEEL, notches));
            }
        }
        if dx_120 != 0 {
            let hwheel_120 = dx_120.saturating_neg();
            events.push(RawInputEvent::new(EV_REL, REL_HWHEEL_HI_RES, hwheel_120));
            self.wheel_rem_x += hwheel_120;
            let notches = self.wheel_rem_x / 120;
            if notches != 0 {
                self.wheel_rem_x -= notches * 120;
                events.push(RawInputEvent::new(EV_REL, REL_HWHEEL, notches));
            }
        }
        events.push(RawInputEvent::syn_report());
        self.sink.write_events(&events)
    }

    pub fn pressed_buttons(&self) -> &BTreeSet<u16> {
        &self.pressed_buttons
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        if self.pressed_buttons.is_empty() {
            return Ok(());
        }
        let mut events = Vec::with_capacity(self.pressed_buttons.len() + 1);
        for &btn in &self.pressed_buttons {
            events.push(RawInputEvent::new(EV_KEY, btn, 0));
        }
        events.push(RawInputEvent::syn_report());
        self.pressed_buttons.clear();
        self.sink.write_events(&events)
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TouchSlot {
    tracking_id: Option<i32>,
    x: i32,
    y: i32,
}

/// Virtual multitouch touchpad (`INPUT_PROP_POINTER`, MT protocol B slots)
/// enabling native 2-finger kinetic scroll & KWin multi-finger gestures.
pub struct VirtualTouchpad {
    sink: Box<dyn EventSink>,
    slots: [TouchSlot; TOUCHPAD_MAX_SLOTS],
    next_tracking_id: i32,
    scroll_active: bool,
    scroll_x: i32,
    scroll_y: i32,
    scroll_total_dist: i32,
    swipe_fingers: usize,
    swipe_x: i32,
    swipe_y: i32,
    pending: Vec<RawInputEvent>,
}

impl VirtualTouchpad {
    pub fn open() -> Result<Self, InputError> {
        let mut dev = UinputDevice::open()?;
        dev.set_evbit(EV_SYN)?;
        dev.set_evbit(EV_KEY)?;
        dev.set_evbit(EV_ABS)?;
        dev.set_propbit(INPUT_PROP_POINTER)?;

        for key in [
            BTN_LEFT,
            BTN_TOUCH,
            BTN_TOOL_FINGER,
            BTN_TOOL_DOUBLETAP,
            BTN_TOOL_TRIPLETAP,
            BTN_TOOL_QUADTAP,
        ] {
            dev.set_keybit(key)?;
        }

        dev.setup_abs(ABS_X, 0, TOUCHPAD_MAX_X, TOUCHPAD_RESOLUTION)?;
        dev.setup_abs(ABS_Y, 0, TOUCHPAD_MAX_Y, TOUCHPAD_RESOLUTION)?;
        dev.setup_abs(ABS_MT_SLOT, 0, (TOUCHPAD_MAX_SLOTS - 1) as i32, 0)?;
        dev.setup_abs(ABS_MT_TRACKING_ID, 0, 65535, 0)?;
        dev.setup_abs(ABS_MT_POSITION_X, 0, TOUCHPAD_MAX_X, TOUCHPAD_RESOLUTION)?;
        dev.setup_abs(ABS_MT_POSITION_Y, 0, TOUCHPAD_MAX_Y, TOUCHPAD_RESOLUTION)?;
        dev.setup_abs(ABS_MT_TOOL_TYPE, 0, 2, 0)?;

        dev.dev_setup_and_create("Pane Virtual Touchpad", 0x0002)?;
        debug!("created uinput multitouch touchpad (INPUT_PROP_POINTER)");
        Ok(Self::from_sink(Box::new(dev)))
    }

    pub(crate) fn from_sink(sink: Box<dyn EventSink>) -> Self {
        Self {
            sink,
            slots: [TouchSlot::default(); TOUCHPAD_MAX_SLOTS],
            next_tracking_id: 1,
            scroll_active: false,
            scroll_x: TOUCHPAD_MAX_X / 2,
            scroll_y: TOUCHPAD_MAX_Y / 2,
            scroll_total_dist: 0,
            swipe_fingers: 0,
            swipe_x: TOUCHPAD_MAX_X / 2,
            swipe_y: TOUCHPAD_MAX_Y / 2,
            pending: Vec::with_capacity(32),
        }
    }

    pub fn active_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.tracking_id.is_some())
            .count()
    }

    pub fn touch_down(&mut self, slot: usize, x: i32, y: i32) -> Result<(), InputError> {
        if slot >= TOUCHPAD_MAX_SLOTS {
            return Err(InputError::InvalidSlot(slot));
        }
        let cx = x.clamp(0, TOUCHPAD_MAX_X);
        let cy = y.clamp(0, TOUCHPAD_MAX_Y);
        let tid = self.next_tracking_id;
        self.next_tracking_id = (self.next_tracking_id % 65000) + 1;
        self.slots[slot] = TouchSlot {
            tracking_id: Some(tid),
            x: cx,
            y: cy,
        };
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_SLOT, slot as i32));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, tid));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_POSITION_X, cx));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_POSITION_Y, cy));
        Ok(())
    }

    pub fn touch_move(&mut self, slot: usize, x: i32, y: i32) -> Result<(), InputError> {
        if slot >= TOUCHPAD_MAX_SLOTS {
            return Err(InputError::InvalidSlot(slot));
        }
        if self.slots[slot].tracking_id.is_none() {
            return self.touch_down(slot, x, y);
        }
        let cx = x.clamp(0, TOUCHPAD_MAX_X);
        let cy = y.clamp(0, TOUCHPAD_MAX_Y);
        self.slots[slot].x = cx;
        self.slots[slot].y = cy;
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_SLOT, slot as i32));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_POSITION_X, cx));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_POSITION_Y, cy));
        Ok(())
    }

    pub fn touch_up(&mut self, slot: usize) -> Result<(), InputError> {
        if slot >= TOUCHPAD_MAX_SLOTS {
            return Err(InputError::InvalidSlot(slot));
        }
        if self.slots[slot].tracking_id.is_none() {
            return Ok(());
        }
        self.slots[slot].tracking_id = None;
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_SLOT, slot as i32));
        self.pending
            .push(RawInputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, -1));
        Ok(())
    }

    /// Flush queued MT slot updates along with single-touch emulation keys
    /// (`BTN_TOUCH`, `BTN_TOOL_*TAP`, `ABS_X`, `ABS_Y`) and `SYN_REPORT`.
    pub fn sync(&mut self) -> Result<(), InputError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let count = self.active_slots();
        self.pending
            .push(RawInputEvent::new(EV_KEY, BTN_TOUCH, i32::from(count > 0)));
        self.pending.push(RawInputEvent::new(
            EV_KEY,
            BTN_TOOL_FINGER,
            i32::from(count == 1),
        ));
        self.pending.push(RawInputEvent::new(
            EV_KEY,
            BTN_TOOL_DOUBLETAP,
            i32::from(count == 2),
        ));
        self.pending.push(RawInputEvent::new(
            EV_KEY,
            BTN_TOOL_TRIPLETAP,
            i32::from(count == 3),
        ));
        self.pending.push(RawInputEvent::new(
            EV_KEY,
            BTN_TOOL_QUADTAP,
            i32::from(count >= 4),
        ));

        if let Some(primary) = self.slots.iter().find(|s| s.tracking_id.is_some()) {
            self.pending
                .push(RawInputEvent::new(EV_ABS, ABS_X, primary.x));
            self.pending
                .push(RawInputEvent::new(EV_ABS, ABS_Y, primary.y));
        }
        self.pending.push(RawInputEvent::syn_report());

        let batch = std::mem::take(&mut self.pending);
        self.sink.write_events(&batch)
    }

    /// Translates continuous `Scroll { dx_120, dy_120, gesture_end }` into
    /// native 2-finger multitouch touchpad motion so libinput/KWin applies
    /// authentic kinetic scroll & browser overscroll physics.
    pub fn scroll_two_finger(
        &mut self,
        dx_120: i32,
        dy_120: i32,
        gesture_end: bool,
    ) -> Result<(), InputError> {
        const FINGER_GAP: i32 = 400;
        const MARGIN: i32 = 500;

        if dx_120 != 0 || dy_120 != 0 {
            if !self.scroll_active {
                self.scroll_x = TOUCHPAD_MAX_X / 2;
                self.scroll_y = TOUCHPAD_MAX_Y / 2;
                self.scroll_total_dist = 0;
                self.touch_down(0, self.scroll_x - FINGER_GAP / 2, self.scroll_y)?;
                self.touch_down(1, self.scroll_x + FINGER_GAP / 2, self.scroll_y)?;
                self.sync()?;
                self.scroll_active = true;
            }

            // Convert 1/120th wheel notch units into touchpad units (~1.25 units per 1/120th).
            // Positive dy_120 (scroll up) maps to moving fingers up/down matching libinput scroll.
            let mut step_x = (dx_120 * 5) / 4;
            let mut step_y = -(dy_120 * 5) / 4;

            // Ensure the initial displacement exceeds libinput's 1.3 mm tap-to-click
            // motion threshold (52 units @ 40/mm) so short scroll flicks never emit
            // a spurious 2-finger tap (BTN_RIGHT) when lifted.
            if self.scroll_total_dist == 0 {
                let mag = step_x.abs().max(step_y.abs());
                if mag > 0 && mag < TOUCHPAD_TAP_CANCEL_UNITS {
                    if step_y.abs() >= step_x.abs() {
                        step_y = step_y.signum() * TOUCHPAD_TAP_CANCEL_UNITS;
                    } else {
                        step_x = step_x.signum() * TOUCHPAD_TAP_CANCEL_UNITS;
                    }
                }
            }

            let next_x = self.scroll_x + step_x;
            let next_y = self.scroll_y + step_y;

            // If a very long scroll approaches the virtual pad edge, cleanly
            // lift & re-center before continuing so coordinates never saturate.
            if !(MARGIN..=TOUCHPAD_MAX_X - MARGIN).contains(&next_x)
                || !(MARGIN..=TOUCHPAD_MAX_Y - MARGIN).contains(&next_y)
            {
                self.touch_up(0)?;
                self.touch_up(1)?;
                self.sync()?;
                self.scroll_x = TOUCHPAD_MAX_X / 2;
                self.scroll_y = TOUCHPAD_MAX_Y / 2;
                self.scroll_total_dist = 0;
                self.touch_down(0, self.scroll_x - FINGER_GAP / 2, self.scroll_y)?;
                self.touch_down(1, self.scroll_x + FINGER_GAP / 2, self.scroll_y)?;
                self.sync()?;
                if step_y.abs() >= step_x.abs()
                    && step_y.abs() < TOUCHPAD_TAP_CANCEL_UNITS
                    && step_y != 0
                {
                    step_y = step_y.signum() * TOUCHPAD_TAP_CANCEL_UNITS;
                } else if step_x.abs() > step_y.abs()
                    && step_x.abs() < TOUCHPAD_TAP_CANCEL_UNITS
                    && step_x != 0
                {
                    step_x = step_x.signum() * TOUCHPAD_TAP_CANCEL_UNITS;
                }
            }

            self.scroll_x = (self.scroll_x + step_x).clamp(MARGIN, TOUCHPAD_MAX_X - MARGIN);
            self.scroll_y = (self.scroll_y + step_y).clamp(MARGIN, TOUCHPAD_MAX_Y - MARGIN);
            self.scroll_total_dist = self
                .scroll_total_dist
                .saturating_add(step_x.abs().max(step_y.abs()));
            self.touch_move(0, self.scroll_x - FINGER_GAP / 2, self.scroll_y)?;
            self.touch_move(1, self.scroll_x + FINGER_GAP / 2, self.scroll_y)?;
            self.sync()?;
        }

        if gesture_end && self.scroll_active {
            self.touch_up(0)?;
            self.touch_up(1)?;
            self.sync()?;
            self.scroll_active = false;
            self.scroll_total_dist = 0;
        }
        Ok(())
    }

    /// Drives 3- or 4-finger KWin workspace/overview swipe gestures.
    pub fn gesture_swipe(
        &mut self,
        fingers: usize,
        dx: i32,
        dy: i32,
        gesture_end: bool,
    ) -> Result<(), InputError> {
        let count = fingers.clamp(3, 4);
        const GAP: i32 = 300;

        if self.swipe_fingers != count && !gesture_end {
            self.release_all()?;
            self.swipe_x = TOUCHPAD_MAX_X / 2;
            self.swipe_y = TOUCHPAD_MAX_Y / 2;
            for i in 0..count {
                let offset = (i as i32 - (count as i32 - 1) / 2) * GAP;
                self.touch_down(i, self.swipe_x + offset, self.swipe_y)?;
            }
            self.sync()?;
            self.swipe_fingers = count;
        }

        if self.swipe_fingers > 0 && (dx != 0 || dy != 0) {
            self.swipe_x = (self.swipe_x + dx).clamp(GAP * 2, TOUCHPAD_MAX_X - GAP * 2);
            self.swipe_y = (self.swipe_y + dy).clamp(GAP, TOUCHPAD_MAX_Y - GAP);
            for i in 0..self.swipe_fingers {
                let offset = (i as i32 - (self.swipe_fingers as i32 - 1) / 2) * GAP;
                self.touch_move(i, self.swipe_x + offset, self.swipe_y)?;
            }
            self.sync()?;
        }

        if gesture_end && self.swipe_fingers > 0 {
            for i in 0..self.swipe_fingers {
                self.touch_up(i)?;
            }
            self.sync()?;
            self.swipe_fingers = 0;
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        let mut any = false;
        for slot in 0..TOUCHPAD_MAX_SLOTS {
            if self.slots[slot].tracking_id.is_some() {
                self.touch_up(slot)?;
                any = true;
            }
        }
        self.scroll_active = false;
        self.scroll_total_dist = 0;
        self.swipe_fingers = 0;
        if any {
            self.sync()?;
        }
        Ok(())
    }
}

impl Drop for VirtualTouchpad {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// Full Linux evdev virtual keyboard with tracked pressed-key state and
/// guaranteed `release_all()` on disconnect and `Drop`.
pub struct VirtualKeyboard {
    sink: Box<dyn EventSink>,
    pressed_keys: BTreeSet<u16>,
}

pub(crate) fn is_valid_keyboard_keycode(code: u16) -> bool {
    // Exclude mouse/gamepad BTN_* range (0x100..=0x15f) so libinput classifies
    // this device purely as a keyboard.
    (1..=KEY_MAX).contains(&code) && !(0x100..=0x15f).contains(&code)
}

impl VirtualKeyboard {
    pub fn open() -> Result<Self, InputError> {
        let mut dev = UinputDevice::open()?;
        dev.set_evbit(EV_SYN)?;
        dev.set_evbit(EV_KEY)?;

        for code in 1..=KEY_MAX {
            if is_valid_keyboard_keycode(code) {
                dev.set_keybit(code)?;
            }
        }
        dev.dev_setup_and_create("Pane Virtual Keyboard", 0x0003)?;
        debug!("created uinput virtual keyboard");
        Ok(Self::from_sink(Box::new(dev)))
    }

    pub(crate) fn from_sink(sink: Box<dyn EventSink>) -> Self {
        Self {
            sink,
            pressed_keys: BTreeSet::new(),
        }
    }

    pub fn key(&mut self, evdev_code: u16, pressed: bool) -> Result<(), InputError> {
        if !is_valid_keyboard_keycode(evdev_code) {
            return Err(InputError::InvalidKeycode(evdev_code));
        }
        if pressed {
            self.pressed_keys.insert(evdev_code);
        } else {
            self.pressed_keys.remove(&evdev_code);
        }
        self.sink.write_events(&[
            RawInputEvent::new(EV_KEY, evdev_code, i32::from(pressed)),
            RawInputEvent::syn_report(),
        ])
    }

    pub fn pressed_keys(&self) -> &BTreeSet<u16> {
        &self.pressed_keys
    }

    pub fn tap_key(&mut self, evdev_code: u16) -> Result<(), InputError> {
        self.key(evdev_code, true)?;
        self.key(evdev_code, false)
    }

    /// Types text whose characters all have a key on a US keyboard (see [`ascii_to_evdev`]).
    pub fn type_ascii(&mut self, text: &str) -> Result<(), InputError> {
        let shift_was_held = self.pressed_keys.contains(&KEY_LEFTSHIFT);
        let mut shift_down = shift_was_held;
        for (code, needs_shift) in text.chars().filter_map(ascii_to_evdev) {
            if needs_shift != shift_down {
                self.key(KEY_LEFTSHIFT, needs_shift)?;
                shift_down = needs_shift;
            }
            self.tap_key(code)?;
        }
        if shift_down != shift_was_held {
            self.key(KEY_LEFTSHIFT, shift_was_held)?;
        }
        Ok(())
    }

    /// Deletes around the caret with Backspace and Delete keystrokes.
    pub fn delete_surrounding(
        &mut self,
        before_chars: u32,
        after_chars: u32,
    ) -> Result<(), InputError> {
        for _ in 0..before_chars.min(MAX_DELETE_SURROUNDING_KEYS) {
            self.tap_key(KEY_BACKSPACE)?;
        }
        for _ in 0..after_chars.min(MAX_DELETE_SURROUNDING_KEYS) {
            self.tap_key(KEY_DELETE)?;
        }
        Ok(())
    }

    /// Releases every key currently held down so no modifier or key stays stuck
    /// if the client disconnects abruptly.
    pub fn release_all(&mut self) -> Result<(), InputError> {
        if self.pressed_keys.is_empty() {
            return Ok(());
        }
        let mut events = Vec::with_capacity(self.pressed_keys.len() + 1);
        for &code in &self.pressed_keys {
            events.push(RawInputEvent::new(EV_KEY, code, 0));
        }
        events.push(RawInputEvent::syn_report());
        self.pressed_keys.clear();
        self.sink.write_events(&events)
    }
}

impl Drop for VirtualKeyboard {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// How continuous `ControlMessage::Scroll` events are injected into KWin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollMode {
    /// Native 2-finger multitouch touchpad gesture for kinetic scroll & overscroll.
    TouchpadKinetic,
    /// Pointer `REL_WHEEL_HI_RES` / `REL_HWHEEL_HI_RES` wheel events (recommended
    /// default: avoids KWin touchpad tap-to-click & Disable-While-Typing conflicts).
    #[default]
    HiResWheel,
}

/// Unified host input injector combining absolute pointer, multitouch
/// touchpad, and keyboard with sequence tracking, multi-monitor coordinate
/// mapping, IME typing fallback, and disconnect cleanup.
pub struct HostInput {
    pub pointer: VirtualPointer,
    pub touchpad: VirtualTouchpad,
    pub keyboard: VirtualKeyboard,
    scroll_mode: ScrollMode,
    output_mapping: Option<PointerOutputMapping>,
    last_pointer_seq: u64,
    last_input_seq: u64,
}

impl HostInput {
    pub fn open(scroll_mode: ScrollMode) -> Result<Self, InputError> {
        let pointer = VirtualPointer::open()?;
        let touchpad = VirtualTouchpad::open()?;
        let keyboard = VirtualKeyboard::open()?;
        Ok(Self {
            pointer,
            touchpad,
            keyboard,
            scroll_mode,
            output_mapping: None,
            last_pointer_seq: 0,
            last_input_seq: 0,
        })
    }

    pub fn set_output_mapping(&mut self, mapping: Option<PointerOutputMapping>) {
        self.output_mapping = mapping;
    }

    pub fn output_mapping(&self) -> Option<PointerOutputMapping> {
        self.output_mapping
    }

    fn map_coords(&self, norm_x: u16, norm_y: u16) -> (u16, u16) {
        match self.output_mapping {
            Some(mapping) => mapping.map_norm(norm_x, norm_y),
            None => (norm_x, norm_y),
        }
    }

    pub fn scroll_mode(&self) -> ScrollMode {
        self.scroll_mode
    }

    pub fn set_scroll_mode(&mut self, mode: ScrollMode) {
        if self.scroll_mode != mode {
            let _ = self.touchpad.release_all();
            self.scroll_mode = mode;
        }
    }

    pub fn last_input_seq(&self) -> u64 {
        self.last_input_seq
    }

    /// Reset monotonic sequence counters when a new client session starts.
    pub fn reset_seq(&mut self) {
        self.last_pointer_seq = 0;
        self.last_input_seq = 0;
    }

    fn note_seq(&mut self, seq: u64) {
        if seq > self.last_input_seq {
            self.last_input_seq = seq;
        }
    }

    /// Apply unreliable pointer motion (drops out-of-order older datagrams).
    pub fn handle_pointer_move(
        &mut self,
        seq: u64,
        norm_x: u16,
        norm_y: u16,
    ) -> Result<(), InputError> {
        if seq != 0 && seq < self.last_pointer_seq {
            return Ok(());
        }
        self.last_pointer_seq = seq;
        self.note_seq(seq);
        let (dx, dy) = self.map_coords(norm_x, norm_y);
        self.pointer.move_abs(dx, dy)
    }

    /// Apply reliable click: always updates `(norm_x, norm_y)` before button
    /// press/release (remapped onto the captured output in multi-monitor setups).
    pub fn handle_pointer_button(
        &mut self,
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), InputError> {
        if seq >= self.last_pointer_seq {
            self.last_pointer_seq = seq;
        }
        self.note_seq(seq);
        let (dx, dy) = self.map_coords(norm_x, norm_y);
        self.pointer.button(dx, dy, button, pressed)
    }

    pub fn handle_scroll(
        &mut self,
        seq: u64,
        dx_120: i32,
        dy_120: i32,
        gesture_end: bool,
    ) -> Result<(), InputError> {
        self.note_seq(seq);
        match self.scroll_mode {
            ScrollMode::TouchpadKinetic => {
                self.touchpad.scroll_two_finger(dx_120, dy_120, gesture_end)
            }
            ScrollMode::HiResWheel => self.pointer.scroll(dx_120, dy_120),
        }
    }

    pub fn handle_key(
        &mut self,
        seq: u64,
        evdev_code: u16,
        pressed: bool,
    ) -> Result<(), InputError> {
        self.note_seq(seq);
        self.keyboard.key(evdev_code, pressed)
    }

    pub fn type_ascii(&mut self, text: &str) -> Result<(), InputError> {
        self.keyboard.type_ascii(text)
    }

    pub fn delete_surrounding(
        &mut self,
        before_chars: u32,
        after_chars: u32,
    ) -> Result<(), InputError> {
        self.keyboard.delete_surrounding(before_chars, after_chars)
    }

    /// Convenience dispatcher for input-related `ControlMessage` variants.
    /// Returns `Ok(true)` if handled, `Ok(false)` for non-uinput messages.
    pub fn handle_control_message(&mut self, msg: &ControlMessage) -> Result<bool, InputError> {
        match msg {
            ControlMessage::PointerButton {
                seq,
                norm_x,
                norm_y,
                button,
                pressed,
            } => {
                self.handle_pointer_button(*seq, *norm_x, *norm_y, *button, *pressed)?;
                Ok(true)
            }
            ControlMessage::Scroll {
                seq,
                dx_120,
                dy_120,
                gesture_end,
            } => {
                self.handle_scroll(*seq, *dx_120, *dy_120, *gesture_end)?;
                Ok(true)
            }
            ControlMessage::Key {
                seq,
                evdev_code,
                pressed,
            } => {
                self.handle_key(*seq, *evdev_code, *pressed)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Release every held key, mouse button, and active touchpad finger.
    /// Call whenever a client disconnects.
    pub fn release_all(&mut self) -> Result<(), InputError> {
        let mut first_err = None;
        if let Err(e) = self.keyboard.release_all() {
            first_err = Some(e);
        }
        if let Err(e) = self.pointer.release_all()
            && first_err.is_none()
        {
            first_err = Some(e);
        }
        if let Err(e) = self.touchpad.release_all()
            && first_err.is_none()
        {
            first_err = Some(e);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for HostInput {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct MockSink {
        events: Arc<Mutex<Vec<RawInputEvent>>>,
    }

    impl EventSink for MockSink {
        fn write_events(&mut self, events: &[RawInputEvent]) -> Result<(), InputError> {
            self.events.lock().unwrap().extend_from_slice(events);
            Ok(())
        }
    }

    fn make_mock_host(scroll_mode: ScrollMode) -> (HostInput, MockSink, MockSink, MockSink) {
        let p_sink = MockSink::default();
        let t_sink = MockSink::default();
        let k_sink = MockSink::default();
        let host = HostInput {
            pointer: VirtualPointer::from_sink(Box::new(p_sink.clone())),
            touchpad: VirtualTouchpad::from_sink(Box::new(t_sink.clone())),
            keyboard: VirtualKeyboard::from_sink(Box::new(k_sink.clone())),
            scroll_mode,
            output_mapping: None,
            last_pointer_seq: 0,
            last_input_seq: 0,
        };
        (host, p_sink, t_sink, k_sink)
    }

    #[test]
    fn click_always_applies_coordinates_before_button_press() {
        let (mut host, p_sink, _, _) = make_mock_host(ScrollMode::HiResWheel);
        host.handle_pointer_button(10, 12345, 54321, MouseButton::Left, true)
            .unwrap();

        let evs = p_sink.events.lock().unwrap();
        assert_eq!(
            &*evs,
            &[
                RawInputEvent::new(EV_ABS, ABS_X, 12345),
                RawInputEvent::new(EV_ABS, ABS_Y, 54321),
                RawInputEvent::syn_report(),
                RawInputEvent::new(EV_KEY, BTN_LEFT, 1),
                RawInputEvent::syn_report(),
            ]
        );
        assert!(host.pointer.pressed_buttons().contains(&BTN_LEFT));
    }

    #[test]
    fn stale_pointer_move_datagrams_are_dropped() {
        let (mut host, p_sink, _, _) = make_mock_host(ScrollMode::HiResWheel);
        host.handle_pointer_move(20, 1000, 2000).unwrap();
        host.handle_pointer_move(19, 9999, 9999).unwrap(); // stale
        host.handle_pointer_move(21, 3000, 4000).unwrap();

        let evs = p_sink.events.lock().unwrap();
        assert_eq!(evs.len(), 6);
        assert_eq!(evs[0], RawInputEvent::new(EV_ABS, ABS_X, 1000));
        assert_eq!(evs[3], RawInputEvent::new(EV_ABS, ABS_X, 3000));
        assert_eq!(host.last_input_seq(), 21);
    }

    #[test]
    fn hi_res_scroll_emits_hi_res_and_accumulates_legacy_notches() {
        let (mut host, p_sink, _, _) = make_mock_host(ScrollMode::HiResWheel);
        assert_eq!(ScrollMode::default(), ScrollMode::HiResWheel);
        host.handle_scroll(1, 60, -60, false).unwrap();
        host.handle_scroll(2, 60, -60, false).unwrap();

        let evs = p_sink.events.lock().unwrap();
        // Vertical preserves sign; horizontal negates Android natural pan to Linux REL_HWHEEL.
        assert!(evs.contains(&RawInputEvent::new(EV_REL, REL_WHEEL_HI_RES, -60)));
        assert!(evs.contains(&RawInputEvent::new(EV_REL, REL_HWHEEL_HI_RES, -60)));
        // Second scroll crosses +/- 120: legacy REL_WHEEL/REL_HWHEEL emitted
        assert!(evs.contains(&RawInputEvent::new(EV_REL, REL_WHEEL, -1)));
        assert!(evs.contains(&RawInputEvent::new(EV_REL, REL_HWHEEL, -1)));
    }

    #[test]
    fn duplicate_coordinate_click_nudges_to_bypass_kernel_abs_dedup() {
        let (mut host, p_sink, _, _) = make_mock_host(ScrollMode::HiResWheel);
        host.handle_pointer_move(1, 32768, 20000).unwrap();
        p_sink.events.lock().unwrap().clear();

        host.handle_pointer_button(2, 32768, 20000, MouseButton::Left, true)
            .unwrap();
        let evs = p_sink.events.lock().unwrap();
        assert_eq!(
            &*evs,
            &[
                RawInputEvent::new(EV_ABS, ABS_X, 32769),
                RawInputEvent::syn_report(),
                RawInputEvent::new(EV_ABS, ABS_X, 32768),
                RawInputEvent::new(EV_ABS, ABS_Y, 20000),
                RawInputEvent::syn_report(),
                RawInputEvent::new(EV_KEY, BTN_LEFT, 1),
                RawInputEvent::syn_report(),
            ]
        );
    }

    #[test]
    fn multi_monitor_output_mapping_targets_exact_output_subrect() {
        // Mirroring the live Fold7 KWin layout:
        // HDMI-A-3 at (1080, 380) 1920x1080 + Virtual-Pane-Virtual at (3000, 380) 1312x1456
        // Combined desktop bbox: min=(1080, 380), size=(3232, 1456)
        let outputs = vec![
            ("HDMI-A-3".to_string(), 1080, 380, 1920, 1080),
            ("Virtual-Pane-Virtual".to_string(), 3000, 380, 1312, 1456),
        ];
        let map_virtual =
            PointerOutputMapping::from_logical_outputs(&outputs, "Pane-Virtual").unwrap();
        assert!(!map_virtual.is_identity());
        assert_eq!(map_virtual.desktop_min_x, 1080);
        assert_eq!(map_virtual.desktop_w, 3232);
        assert_eq!(map_virtual.desktop_h, 1456);

        // Top-left of Pane-Virtual: x = 1920 / 3232 * 65535 = 38932, y = 0
        let (x0, y0) = map_virtual.map_norm(0, 0);
        assert!((i32::from(x0) - 38932).abs() <= 1);
        assert_eq!(y0, 0);

        // Bottom-right of Pane-Virtual: (65535, 65535)
        assert_eq!(map_virtual.map_norm(ABS_MAX, ABS_MAX), (ABS_MAX, ABS_MAX));

        // Verify HostInput applies mapping on both move and click
        let (mut host, p_sink, _, _) = make_mock_host(ScrollMode::HiResWheel);
        host.set_output_mapping(Some(map_virtual));
        host.handle_pointer_button(1, 0, 0, MouseButton::Left, true)
            .unwrap();
        let evs = p_sink.events.lock().unwrap();
        assert_eq!(evs[0], RawInputEvent::new(EV_ABS, ABS_X, x0 as i32));
        assert_eq!(evs[1], RawInputEvent::new(EV_ABS, ABS_Y, 0));
    }

    #[test]
    fn touchpad_short_flick_exceeds_tap_cancel_threshold() {
        let (mut host, _, t_sink, _) = make_mock_host(ScrollMode::TouchpadKinetic);
        // Tiny 1-unit flick should still move >= TOUCHPAD_TAP_CANCEL_UNITS before lift
        host.handle_scroll(1, 0, -4, false).unwrap();
        host.handle_scroll(2, 0, 0, true).unwrap();

        let evs = t_sink.events.lock().unwrap();
        let y_positions: Vec<i32> = evs
            .iter()
            .filter(|e| e.type_ == EV_ABS && e.code == ABS_MT_POSITION_Y)
            .map(|e| e.value)
            .collect();
        let min_y = *y_positions.iter().min().unwrap();
        let max_y = *y_positions.iter().max().unwrap();
        assert!(max_y - min_y >= TOUCHPAD_TAP_CANCEL_UNITS);
    }

    #[test]
    fn utf8_typing_and_delete_surrounding_fallback_work_without_pane_im() {
        let (mut host, _, _, k_sink) = make_mock_host(ScrollMode::HiResWheel);

        // Printable ASCII with uppercase, symbols, newline, tab -> typed directly
        host.type_ascii("Hi! 42\n").unwrap();
        let evs = k_sink.events.lock().unwrap();
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, KEY_LEFTSHIFT, 1)));
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, KEY_H, 1)));
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, KEY_I, 1)));
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, KEY_1, 1))); // '!' = Shift+1
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, KEY_ENTER, 1)));
        // Shift must not remain stuck after typing
        assert!(!host.keyboard.pressed_keys().contains(&KEY_LEFTSHIFT));
        drop(evs);

        // DeleteSurrounding taps KEY_BACKSPACE and KEY_DELETE
        k_sink.events.lock().unwrap().clear();
        host.delete_surrounding(2, 1).unwrap();
        let evs = k_sink.events.lock().unwrap();
        let bs_presses = evs
            .iter()
            .filter(|e| **e == RawInputEvent::new(EV_KEY, KEY_BACKSPACE, 1))
            .count();
        let del_presses = evs
            .iter()
            .filter(|e| **e == RawInputEvent::new(EV_KEY, KEY_DELETE, 1))
            .count();
        assert_eq!(bs_presses, 2);
        assert_eq!(del_presses, 1);
    }

    #[test]
    fn live_wayland_output_mapping_query_smoke_test() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        let mapping =
            query_wayland_output_mapping("HDMI-A-3").expect("query zxdg_output_manager_v1");
        if let Some(m) = mapping {
            assert!(m.output_w > 0 && m.output_h > 0);
            assert!(m.desktop_w >= m.output_w && m.desktop_h >= m.output_h);
        }
    }

    #[test]
    fn touchpad_two_finger_scroll_and_lift() {
        let (mut host, _, t_sink, _) = make_mock_host(ScrollMode::TouchpadKinetic);
        host.handle_scroll(1, 0, -120, false).unwrap();
        assert_eq!(host.touchpad.active_slots(), 2);

        host.handle_scroll(2, 0, 0, true).unwrap();
        assert_eq!(host.touchpad.active_slots(), 0);

        let evs = t_sink.events.lock().unwrap();
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, BTN_TOOL_DOUBLETAP, 1)));
        assert!(evs.contains(&RawInputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, -1)));
        assert!(evs.contains(&RawInputEvent::new(EV_KEY, BTN_TOUCH, 0)));
    }

    #[test]
    fn keyboard_release_all_clears_held_keys_and_buttons() {
        let (mut host, p_sink, t_sink, k_sink) = make_mock_host(ScrollMode::TouchpadKinetic);
        // Hold Left Ctrl (29) + C (46) + Left Mouse Button + 2-finger scroll
        host.handle_key(1, 29, true).unwrap();
        host.handle_key(2, 46, true).unwrap();
        host.handle_pointer_button(3, 500, 500, MouseButton::Left, true)
            .unwrap();
        host.handle_scroll(4, 0, -60, false).unwrap();

        assert_eq!(host.keyboard.pressed_keys().len(), 2);
        assert_eq!(host.pointer.pressed_buttons().len(), 1);
        assert_eq!(host.touchpad.active_slots(), 2);

        host.release_all().unwrap();

        assert!(host.keyboard.pressed_keys().is_empty());
        assert!(host.pointer.pressed_buttons().is_empty());
        assert_eq!(host.touchpad.active_slots(), 0);

        let k_evs = k_sink.events.lock().unwrap();
        assert!(k_evs.contains(&RawInputEvent::new(EV_KEY, 29, 0)));
        assert!(k_evs.contains(&RawInputEvent::new(EV_KEY, 46, 0)));

        let p_evs = p_sink.events.lock().unwrap();
        assert!(p_evs.contains(&RawInputEvent::new(EV_KEY, BTN_LEFT, 0)));

        let t_evs = t_sink.events.lock().unwrap();
        assert!(t_evs.contains(&RawInputEvent::new(EV_KEY, BTN_TOUCH, 0)));
    }

    #[test]
    fn rejects_mouse_button_codes_on_keyboard() {
        let (mut host, _, _, _) = make_mock_host(ScrollMode::TouchpadKinetic);
        assert!(host.handle_key(1, BTN_LEFT, true).is_err());
        assert!(host.handle_key(2, 0, true).is_err());
    }

    #[test]
    fn touchpad_three_finger_swipe_and_drop_releases_held_inputs() {
        let (mut host, p_sink, t_sink, k_sink) = make_mock_host(ScrollMode::TouchpadKinetic);
        host.touchpad.gesture_swipe(3, 120, 0, false).unwrap();
        assert_eq!(host.touchpad.active_slots(), 3);
        host.touchpad.gesture_swipe(3, 0, 0, true).unwrap();
        assert_eq!(host.touchpad.active_slots(), 0);

        // Long scroll triggers clean re-centering without panicking or saturating.
        for seq in 1..=30 {
            host.handle_scroll(seq, 0, -240, false).unwrap();
        }
        assert_eq!(host.touchpad.active_slots(), 2);

        // Verify handle_control_message routes input messages and ignores non-input.
        assert!(
            host.handle_control_message(&ControlMessage::Key {
                seq: 31,
                evdev_code: 42, // KEY_LEFTSHIFT
                pressed: true,
            })
            .unwrap()
        );
        assert!(
            !host
                .handle_control_message(&ControlMessage::SessionPause { paused: true })
                .unwrap()
        );
        assert!(
            host.handle_control_message(&ControlMessage::PointerButton {
                seq: 32,
                norm_x: 1000,
                norm_y: 2000,
                button: MouseButton::Right,
                pressed: true,
            })
            .unwrap()
        );

        // Dropping HostInput must automatically release all held keys, buttons, and touches.
        drop(host);
        assert!(
            k_sink
                .events
                .lock()
                .unwrap()
                .contains(&RawInputEvent::new(EV_KEY, 42, 0))
        );
        assert!(
            p_sink
                .events
                .lock()
                .unwrap()
                .contains(&RawInputEvent::new(EV_KEY, BTN_RIGHT, 0))
        );
        assert!(
            t_sink
                .events
                .lock()
                .unwrap()
                .contains(&RawInputEvent::new(EV_KEY, BTN_TOUCH, 0))
        );
    }

    #[test]
    fn live_uinput_create_and_destroy_smoke_test() {
        if !Path::new("/dev/uinput").exists() {
            return;
        }
        match OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
        {
            Ok(_) => {}
            Err(_) => return, // Skip gracefully in restricted CI sandboxes
        }
        let mut host = HostInput::open(ScrollMode::TouchpadKinetic)
            .expect("open real /dev/uinput devices without root");
        // Verify clean release_all and Drop destroy without error
        host.release_all().expect("release_all succeeds");
        drop(host);
    }
}
