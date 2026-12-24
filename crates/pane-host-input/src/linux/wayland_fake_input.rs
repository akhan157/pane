//! Isolated Wayland input backend using KDE's `org_kde_kwin_fake_input`
//! protocol.
//!
//! Connects directly to a dedicated `kwin_wayland --virtual --socket <sock>`
//! compositor so all pointer moves, clicks, scrolling, and keyboard events stay
//! 100% inside the isolated virtual desktop and NEVER touch `/dev/uinput` or
//! the user's primary desktop cursor/keyboard.

use std::collections::BTreeSet;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use pane_proto::{ControlMessage, MouseButton};
use tracing::{debug, info, warn};
use wayland_client::protocol::{wl_keyboard, wl_pointer, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use super::fake_input_protocol::org_kde_kwin_fake_input;
use super::uinput::{
    HostInput, InputError, KEY_BACKSPACE, KEY_DELETE, KEY_LEFTSHIFT, MAX_DELETE_SURROUNDING_KEYS,
    ScrollMode, ascii_to_evdev, char_to_keysym, is_valid_keyboard_keycode, mouse_button_to_evdev,
};
use crate::pointer::{ABS_MAX, InputTarget, PointerOutputMapping};

/// Wayland `wl_pointer::axis` logical pixels per 1/120th scroll wheel notch
/// (standard Wayland discrete notch = 15.0 logical px).
const WAYLAND_AXIS_PX_PER_120: f64 = 15.0 / 120.0;

/// Resolves a Wayland socket name (e.g. `"pane-isolated-1"` or an absolute
/// path `"/run/user/1000/pane-isolated-1"`) to its filesystem path.
pub fn resolve_wayland_socket_path(socket_name: &str) -> Result<PathBuf, InputError> {
    let trimmed = socket_name.trim();
    if trimmed.is_empty() {
        return Err(InputError::Wayland("empty Wayland socket name".into()));
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        return Ok(path);
    }
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map_err(|_| InputError::Wayland("XDG_RUNTIME_DIR is not set".into()))?;
    Ok(PathBuf::from(runtime_dir).join(path))
}

/// Converts normalized `(0..=65535)` pointer coordinates into logical pixel
/// coordinates `(0.0..logical_w, 0.0..logical_h)` for `pointer_motion_absolute`.
pub fn norm_to_logical(norm_x: u16, norm_y: u16, logical_w: u32, logical_h: u32) -> (f64, f64) {
    let w = logical_w.max(1) as f64;
    let h = logical_h.max(1) as f64;
    let x = (f64::from(norm_x) / f64::from(ABS_MAX)) * w;
    let y = (f64::from(norm_y) / f64::from(ABS_MAX)) * h;
    (x, y)
}

/// Converts Android `dx_120`/`dy_120` scroll deltas into Wayland
/// `wl_pointer::axis` deltas `(horizontal_px, vertical_px)`.
///
/// Android natural 2-finger swipe:
/// - Swiping UP (scroll page down) sends `dy_120 < 0` -> Wayland vertical axis `+` (down).
/// - Swiping LEFT (scroll page right) sends `dx_120 < 0` -> Wayland horizontal axis `+` (right).
pub fn scroll_120_to_wayland_axis(dx_120: i32, dy_120: i32) -> (f64, f64) {
    let horiz = -(f64::from(dx_120)) * WAYLAND_AXIS_PX_PER_120;
    let vert = -(f64::from(dy_120)) * WAYLAND_AXIS_PX_PER_120;
    (horiz, vert)
}

/// Low-level transport abstraction enabling real `org_kde_kwin_fake_input`
/// Wayland dispatch and in-memory mock verification in unit tests.
pub(crate) trait FakeInputTransport: Send {
    fn pointer_motion_absolute(&mut self, x: f64, y: f64) -> Result<(), InputError>;
    fn button(&mut self, evdev_btn: u32, pressed: bool) -> Result<(), InputError>;
    fn axis(&mut self, axis: u32, value: f64) -> Result<(), InputError>;
    fn keyboard_key(&mut self, evdev_code: u32, pressed: bool) -> Result<(), InputError>;
    /// Types a character that may not exist on the keyboard layout.
    fn keyboard_keysym(&mut self, keysym: u32, pressed: bool) -> Result<(), InputError>;
    fn flush(&mut self) -> Result<(), InputError>;
    fn roundtrip(&mut self) -> Result<(), InputError>;
    fn destroy(&mut self);
}

struct FakeInputRegistryState {
    fake_input: Option<org_kde_kwin_fake_input::OrgKdeKwinFakeInput>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for FakeInputRegistryState {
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
            && interface == "org_kde_kwin_fake_input"
            && state.fake_input.is_none()
        {
            let proxy = registry.bind::<org_kde_kwin_fake_input::OrgKdeKwinFakeInput, _, _>(
                name,
                version.min(6),
                qh,
                (),
            );
            state.fake_input = Some(proxy);
        }
    }
}

impl Dispatch<org_kde_kwin_fake_input::OrgKdeKwinFakeInput, ()> for FakeInputRegistryState {
    fn event(
        _: &mut Self,
        _: &org_kde_kwin_fake_input::OrgKdeKwinFakeInput,
        _: org_kde_kwin_fake_input::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

struct WaylandFakeInputTransport {
    conn: Connection,
    queue: EventQueue<FakeInputRegistryState>,
    state: FakeInputRegistryState,
    fake_input: org_kde_kwin_fake_input::OrgKdeKwinFakeInput,
    destroyed: bool,
}

impl WaylandFakeInputTransport {
    fn connect(socket_name: &str) -> Result<Self, InputError> {
        let socket_path = resolve_wayland_socket_path(socket_name)?;
        let stream = UnixStream::connect(&socket_path).map_err(|e| {
            InputError::Wayland(format!(
                "connect isolated Wayland socket {}: {e}",
                socket_path.display()
            ))
        })?;
        let conn = Connection::from_socket(stream)
            .map_err(|e| InputError::Wayland(format!("Wayland Connection::from_socket: {e}")))?;

        let mut queue = conn.new_event_queue::<FakeInputRegistryState>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());

        let mut state = FakeInputRegistryState { fake_input: None };
        queue
            .roundtrip(&mut state)
            .map_err(|e| InputError::Wayland(format!("Wayland registry roundtrip: {e}")))?;

        let fake_input = state.fake_input.clone().ok_or_else(|| {
            InputError::Wayland(format!(
                "org_kde_kwin_fake_input not advertised on {}",
                socket_path.display()
            ))
        })?;

        fake_input.authenticate("pane".into(), "Isolated virtual desktop input".into());
        queue
            .roundtrip(&mut state)
            .map_err(|e| InputError::Wayland(format!("fake_input authenticate roundtrip: {e}")))?;

        debug!(
            socket = %socket_path.display(),
            "connected and authenticated org_kde_kwin_fake_input"
        );

        Ok(Self {
            conn,
            queue,
            state,
            fake_input,
            destroyed: false,
        })
    }
}

impl FakeInputTransport for WaylandFakeInputTransport {
    fn pointer_motion_absolute(&mut self, x: f64, y: f64) -> Result<(), InputError> {
        self.fake_input.pointer_motion_absolute(x, y);
        Ok(())
    }

    fn button(&mut self, evdev_btn: u32, pressed: bool) -> Result<(), InputError> {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed as u32
        } else {
            wl_pointer::ButtonState::Released as u32
        };
        self.fake_input.button(evdev_btn, state);
        Ok(())
    }

    fn axis(&mut self, axis: u32, value: f64) -> Result<(), InputError> {
        self.fake_input.axis(axis, value);
        Ok(())
    }

    fn keyboard_key(&mut self, evdev_code: u32, pressed: bool) -> Result<(), InputError> {
        let state = if pressed {
            wl_keyboard::KeyState::Pressed as u32
        } else {
            wl_keyboard::KeyState::Released as u32
        };
        self.fake_input.keyboard_key(evdev_code, state);
        Ok(())
    }

    fn keyboard_keysym(&mut self, keysym: u32, pressed: bool) -> Result<(), InputError> {
        if self.fake_input.version() < 6 {
            return Err(InputError::Wayland(
                "this KWin cannot type Unicode directly".into(),
            ));
        }
        self.fake_input.keyboard_keysym(keysym, u32::from(pressed));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), InputError> {
        self.conn
            .flush()
            .map_err(|e| InputError::Wayland(format!("Wayland flush failed: {e}")))
    }

    fn roundtrip(&mut self) -> Result<(), InputError> {
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|e| InputError::Wayland(format!("Wayland roundtrip failed: {e}")))?;
        Ok(())
    }

    fn destroy(&mut self) {
        if !self.destroyed {
            self.destroyed = true;
            self.fake_input.destroy();
            if let Err(err) = self.conn.flush() {
                warn!("fake_input destroy flush failed: {err}");
            }
        }
    }
}

/// Isolated Wayland input injector bound exclusively to a single
/// `kwin_wayland --virtual --socket <sock>` compositor via
/// `org_kde_kwin_fake_input`.
pub struct WaylandFakeInput {
    transport: Box<dyn FakeInputTransport>,
    logical_w: u32,
    logical_h: u32,
    /// Where the streamed output lies among the compositor's outputs.
    origin: (f64, f64),
    pressed_buttons: BTreeSet<u16>,
    pressed_keys: BTreeSet<u16>,
    last_pointer_seq: u64,
    last_input_seq: u64,
}

impl WaylandFakeInput {
    /// Connects to `$XDG_RUNTIME_DIR/<socket_name>` (or an absolute socket
    /// path), binds `org_kde_kwin_fake_input`, and authenticates for isolated
    /// virtual desktop input.
    pub fn connect(socket_name: &str, logical_w: u32, logical_h: u32) -> Result<Self, InputError> {
        let transport = WaylandFakeInputTransport::connect(socket_name)?;
        Ok(Self::from_transport(
            Box::new(transport),
            logical_w,
            logical_h,
        ))
    }

    pub(crate) fn from_transport(
        transport: Box<dyn FakeInputTransport>,
        logical_w: u32,
        logical_h: u32,
    ) -> Self {
        Self {
            transport,
            logical_w: logical_w.max(1),
            logical_h: logical_h.max(1),
            origin: (0.0, 0.0),
            pressed_buttons: BTreeSet::new(),
            pressed_keys: BTreeSet::new(),
            last_pointer_seq: 0,
            last_input_seq: 0,
        }
    }

    pub fn set_logical_size(&mut self, logical_w: u32, logical_h: u32) {
        self.logical_w = logical_w.max(1);
        self.logical_h = logical_h.max(1);
    }

    fn position(&self, norm_x: u16, norm_y: u16) -> (f64, f64) {
        let (x, y) = norm_to_logical(norm_x, norm_y, self.logical_w, self.logical_h);
        (x + self.origin.0, y + self.origin.1)
    }

    pub fn logical_size(&self) -> (u32, u32) {
        (self.logical_w, self.logical_h)
    }

    pub fn last_input_seq(&self) -> u64 {
        self.last_input_seq
    }

    pub fn reset_seq(&mut self) {
        self.last_pointer_seq = 0;
        self.last_input_seq = 0;
    }

    pub fn pressed_buttons(&self) -> &BTreeSet<u16> {
        &self.pressed_buttons
    }

    pub fn pressed_keys(&self) -> &BTreeSet<u16> {
        &self.pressed_keys
    }

    /// Performs a Wayland roundtrip against the isolated compositor to confirm
    /// all queued fake-input requests were accepted without protocol errors.
    pub fn roundtrip(&mut self) -> Result<(), InputError> {
        self.transport.roundtrip()
    }

    fn note_seq(&mut self, seq: u64) {
        if seq > self.last_input_seq {
            self.last_input_seq = seq;
        }
    }

    /// Apply unreliable pointer motion (drops stale out-of-order datagrams).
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
        let (x, y) = self.position(norm_x, norm_y);
        self.transport.pointer_motion_absolute(x, y)?;
        self.transport.flush()
    }

    /// Apply reliable click: always updates `pointer_motion_absolute` BEFORE
    /// sending the button press/release.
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
        let (x, y) = self.position(norm_x, norm_y);
        let code = mouse_button_to_evdev(button);
        if pressed {
            self.pressed_buttons.insert(code);
        } else {
            self.pressed_buttons.remove(&code);
        }
        self.transport.pointer_motion_absolute(x, y)?;
        self.transport.button(u32::from(code), pressed)?;
        self.transport.flush()
    }

    /// Injects smooth vertical/horizontal scrolling via `fake_input.axis`.
    pub fn handle_scroll(
        &mut self,
        seq: u64,
        dx_120: i32,
        dy_120: i32,
        _gesture_end: bool,
    ) -> Result<(), InputError> {
        self.note_seq(seq);
        if dx_120 == 0 && dy_120 == 0 {
            return Ok(());
        }
        let (horiz, vert) = scroll_120_to_wayland_axis(dx_120, dy_120);
        if dy_120 != 0 {
            self.transport
                .axis(wl_pointer::Axis::VerticalScroll as u32, vert)?;
        }
        if dx_120 != 0 {
            self.transport
                .axis(wl_pointer::Axis::HorizontalScroll as u32, horiz)?;
        }
        self.transport.flush()
    }

    fn key_raw(&mut self, evdev_code: u16, pressed: bool) -> Result<(), InputError> {
        if !is_valid_keyboard_keycode(evdev_code) {
            return Err(InputError::InvalidKeycode(evdev_code));
        }
        if pressed {
            self.pressed_keys.insert(evdev_code);
        } else {
            self.pressed_keys.remove(&evdev_code);
        }
        self.transport
            .keyboard_key(u32::from(evdev_code), pressed)?;
        self.transport.flush()
    }

    pub fn handle_key(
        &mut self,
        seq: u64,
        evdev_code: u16,
        pressed: bool,
    ) -> Result<(), InputError> {
        self.note_seq(seq);
        self.key_raw(evdev_code, pressed)
    }

    fn tap_key(&mut self, evdev_code: u16) -> Result<(), InputError> {
        self.key_raw(evdev_code, true)?;
        self.key_raw(evdev_code, false)
    }

    /// Types `text` by keystroke. Characters outside US ASCII go through a keysym, so any
    /// language and emoji work without touching the clipboard.
    pub fn type_text(&mut self, text: &str) -> Result<(), InputError> {
        for ch in text.chars() {
            match ascii_to_evdev(ch) {
                Some((code, needs_shift)) => {
                    let shift_held = self.pressed_keys.contains(&KEY_LEFTSHIFT);
                    if needs_shift != shift_held {
                        self.key_raw(KEY_LEFTSHIFT, needs_shift)?;
                    }
                    self.tap_key(code)?;
                    if needs_shift != shift_held {
                        self.key_raw(KEY_LEFTSHIFT, shift_held)?;
                    }
                }
                None => {
                    let keysym = char_to_keysym(ch);
                    self.transport.keyboard_keysym(keysym, true)?;
                    self.transport.keyboard_keysym(keysym, false)?;
                }
            }
        }
        self.transport.flush()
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

    /// Convenience dispatcher for input-related `ControlMessage` variants.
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

    /// Releases every held virtual key and mouse button on the isolated
    /// compositor (call on disconnect or pause; also runs in `Drop`).
    pub fn release_all(&mut self) -> Result<(), InputError> {
        let mut changed = false;
        let keys: Vec<u16> = self.pressed_keys.iter().copied().collect();
        self.pressed_keys.clear();
        for code in keys {
            self.transport.keyboard_key(u32::from(code), false)?;
            changed = true;
        }
        let buttons: Vec<u16> = self.pressed_buttons.iter().copied().collect();
        self.pressed_buttons.clear();
        for btn in buttons {
            self.transport.button(u32::from(btn), false)?;
            changed = true;
        }
        if changed {
            self.transport.flush()?;
        }
        Ok(())
    }
}

impl Drop for WaylandFakeInput {
    fn drop(&mut self) {
        let _ = self.release_all();
        self.transport.destroy();
    }
}

/// Unified host input facade allowing `paned` to switch seamlessly between
/// `/dev/uinput` (Mirror / Extended Virtual) and `org_kde_kwin_fake_input`
/// (Isolated Virtual Desktop) without duplicating session dispatch logic.
pub enum InputBackend {
    Uinput {
        input: Box<HostInput>,
        /// Types characters uinput has no key for. Opened when first needed.
        unicode: Option<WaylandFakeInput>,
    },
    Compositor(WaylandFakeInput),
}

impl InputBackend {
    /// A separate desktop gets input through its own compositor and never through uinput, so it
    /// cannot move the pointer or type on the main desktop.
    pub fn open(target: &InputTarget) -> Result<Self, InputError> {
        if let Some(desktop) = &target.separate_desktop {
            return Self::open_isolated(desktop, target.logical_width, target.logical_height);
        }
        Self::open_uinput(ScrollMode::HiResWheel)
            .map(|mut input| {
                input.set_output_mapping(target.mapping);
                input
            })
            .or_else(|err| {
                info!("No access to uinput ({err}), asking the compositor instead");
                let (x, y, w, h) = target
                    .mapping
                    .map_or((0, 0, target.logical_width, target.logical_height), |m| {
                        (m.output_x, m.output_y, m.output_w, m.output_h)
                    });
                Self::open_main(x, y, w, h)
            })
    }

    pub fn open_uinput(scroll_mode: ScrollMode) -> Result<Self, InputError> {
        Ok(Self::Uinput {
            input: Box::new(HostInput::open(scroll_mode)?),
            unicode: None,
        })
    }

    pub fn open_isolated(
        socket_name: &str,
        logical_w: u32,
        logical_h: u32,
    ) -> Result<Self, InputError> {
        Ok(Self::Compositor(WaylandFakeInput::connect(
            socket_name,
            logical_w,
            logical_h,
        )?))
    }

    /// The desktop this process belongs to, through its compositor. For PCs where uinput is not
    /// accessible.
    pub fn open_main(x: i32, y: i32, logical_w: u32, logical_h: u32) -> Result<Self, InputError> {
        let socket = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let mut input = WaylandFakeInput::connect(&socket, logical_w, logical_h)?;
        input.origin = (x.into(), y.into());
        Ok(Self::Compositor(input))
    }

    pub fn is_isolated(&self) -> bool {
        matches!(self, Self::Compositor(_))
    }

    pub fn set_output_mapping(&mut self, mapping: Option<PointerOutputMapping>) {
        if let Self::Uinput { input: u, .. } = self {
            u.set_output_mapping(mapping);
        }
    }

    pub fn set_logical_size(&mut self, logical_w: u32, logical_h: u32) {
        if let Self::Compositor(w) = self {
            w.set_logical_size(logical_w, logical_h);
        }
    }

    pub fn last_input_seq(&self) -> u64 {
        match self {
            Self::Uinput { input: u, .. } => u.last_input_seq(),
            Self::Compositor(w) => w.last_input_seq(),
        }
    }

    pub fn reset_seq(&mut self) {
        match self {
            Self::Uinput { input: u, .. } => u.reset_seq(),
            Self::Compositor(w) => w.reset_seq(),
        }
    }

    pub fn handle_pointer_move(
        &mut self,
        seq: u64,
        norm_x: u16,
        norm_y: u16,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput { input: u, .. } => u.handle_pointer_move(seq, norm_x, norm_y),
            Self::Compositor(w) => w.handle_pointer_move(seq, norm_x, norm_y),
        }
    }

    pub fn handle_pointer_button(
        &mut self,
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput { input: u, .. } => {
                u.handle_pointer_button(seq, norm_x, norm_y, button, pressed)
            }
            Self::Compositor(w) => w.handle_pointer_button(seq, norm_x, norm_y, button, pressed),
        }
    }

    pub fn handle_scroll(
        &mut self,
        seq: u64,
        dx_120: i32,
        dy_120: i32,
        gesture_end: bool,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput { input: u, .. } => u.handle_scroll(seq, dx_120, dy_120, gesture_end),
            Self::Compositor(w) => w.handle_scroll(seq, dx_120, dy_120, gesture_end),
        }
    }

    pub fn handle_key(
        &mut self,
        seq: u64,
        evdev_code: u16,
        pressed: bool,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput { input: u, .. } => u.handle_key(seq, evdev_code, pressed),
            Self::Compositor(w) => w.handle_key(seq, evdev_code, pressed),
        }
    }

    pub fn handle_control_message(&mut self, msg: &ControlMessage) -> Result<bool, InputError> {
        match self {
            Self::Uinput { input: u, .. } => u.handle_control_message(msg),
            Self::Compositor(w) => w.handle_control_message(msg),
        }
    }

    /// Types `text` by keystroke, in any script.
    pub fn type_text(&mut self, text: &str) -> Result<(), InputError> {
        match self {
            Self::Compositor(w) => w.type_text(text),
            Self::Uinput { input, .. } if text.chars().all(|c| ascii_to_evdev(c).is_some()) => {
                input.type_ascii(text)
            }
            // The whole text takes one path: uinput and Wayland events may overtake each other.
            Self::Uinput { unicode, .. } => {
                if unicode.is_none() {
                    let socket = std::env::var("WAYLAND_DISPLAY")
                        .map_err(|_| InputError::Wayland("WAYLAND_DISPLAY is not set".into()))?;
                    *unicode = Some(WaylandFakeInput::connect(&socket, 1, 1)?);
                }
                let result = unicode.as_mut().unwrap().type_text(text);
                if result.is_err() {
                    *unicode = None;
                }
                result
            }
        }
    }

    pub fn delete_surrounding(
        &mut self,
        before_chars: u32,
        after_chars: u32,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput { input, .. } => input.delete_surrounding(before_chars, after_chars),
            Self::Compositor(w) => w.delete_surrounding(before_chars, after_chars),
        }
    }

    pub fn release_all(&mut self) -> Result<(), InputError> {
        match self {
            Self::Uinput { input: u, .. } => u.release_all(),
            Self::Compositor(w) => w.release_all(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::uinput::BTN_LEFT;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone, PartialEq)]
    enum MockOp {
        MoveAbs(f64, f64),
        Button(u32, bool),
        Axis(u32, f64),
        Key(u32, bool),
        Keysym(u32, bool),
        Flush,
        Destroy,
    }

    #[derive(Clone, Default)]
    struct MockTransport {
        ops: Arc<Mutex<Vec<MockOp>>>,
    }

    impl FakeInputTransport for MockTransport {
        fn pointer_motion_absolute(&mut self, x: f64, y: f64) -> Result<(), InputError> {
            self.ops.lock().unwrap().push(MockOp::MoveAbs(x, y));
            Ok(())
        }
        fn button(&mut self, evdev_btn: u32, pressed: bool) -> Result<(), InputError> {
            self.ops
                .lock()
                .unwrap()
                .push(MockOp::Button(evdev_btn, pressed));
            Ok(())
        }
        fn axis(&mut self, axis: u32, value: f64) -> Result<(), InputError> {
            self.ops.lock().unwrap().push(MockOp::Axis(axis, value));
            Ok(())
        }
        fn keyboard_key(&mut self, evdev_code: u32, pressed: bool) -> Result<(), InputError> {
            self.ops
                .lock()
                .unwrap()
                .push(MockOp::Key(evdev_code, pressed));
            Ok(())
        }
        fn keyboard_keysym(&mut self, keysym: u32, pressed: bool) -> Result<(), InputError> {
            self.ops
                .lock()
                .unwrap()
                .push(MockOp::Keysym(keysym, pressed));
            Ok(())
        }
        fn flush(&mut self) -> Result<(), InputError> {
            self.ops.lock().unwrap().push(MockOp::Flush);
            Ok(())
        }
        fn roundtrip(&mut self) -> Result<(), InputError> {
            Ok(())
        }
        fn destroy(&mut self) {
            self.ops.lock().unwrap().push(MockOp::Destroy);
        }
    }

    fn assert_send<T: Send>() {}

    #[test]
    fn types_are_send_for_tokio_mutex() {
        assert_send::<WaylandFakeInput>();
        assert_send::<InputBackend>();
    }

    #[test]
    fn maps_coordinates_clicks_scroll_keys_and_releases_on_drop() {
        let mock = MockTransport::default();
        let mut input = WaylandFakeInput::from_transport(Box::new(mock.clone()), 1312, 1456);

        // Latest-seq-wins pointer move
        input.handle_pointer_move(10, ABS_MAX, 0).unwrap();
        input.handle_pointer_move(9, 0, ABS_MAX).unwrap(); // stale, dropped
        assert_eq!(input.last_input_seq(), 10);

        // Click always applies pointer_motion_absolute BEFORE button press
        input
            .handle_pointer_button(11, 0, ABS_MAX, MouseButton::Left, true)
            .unwrap();

        // Natural scroll mapping: dy_120 = -120 -> vertical +15.0 (scroll down)
        input.handle_scroll(12, -120, -120, false).unwrap();

        // Hold a key, type ASCII, check non-ASCII atomic fallback, delete surrounding
        input.handle_key(13, 29 /* KEY_LEFTCTRL */, true).unwrap();
        input.type_text("Hé🚀").unwrap();
        input.delete_surrounding(2, 1).unwrap();

        // Drop must release held keys & buttons and destroy fake_input
        drop(input);

        let ops = mock.ops.lock().unwrap();
        assert_eq!(ops[0], MockOp::MoveAbs(1312.0, 0.0));
        assert_eq!(ops[1], MockOp::Flush);
        assert_eq!(ops[2], MockOp::MoveAbs(0.0, 1456.0));
        assert_eq!(ops[3], MockOp::Button(u32::from(BTN_LEFT), true));
        assert!(ops.contains(&MockOp::Axis(0, 15.0)));
        assert!(ops.contains(&MockOp::Axis(1, 15.0)));
        let keysyms: Vec<_> = ops
            .iter()
            .filter_map(|op| match op {
                MockOp::Keysym(k, true) => Some(*k),
                _ => None,
            })
            .collect();
        assert_eq!(keysyms, vec![0xe9, 0x0101_f680]);
        // Drop released held KEY_LEFTCTRL and BTN_LEFT before Destroy
        assert!(ops.contains(&MockOp::Key(29, false)));
        assert!(ops.contains(&MockOp::Button(u32::from(BTN_LEFT), false)));
        assert_eq!(ops.last(), Some(&MockOp::Destroy));
    }

    #[test]
    fn live_isolated_kwin_wayland_fake_input_smoke_test() {
        let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") else {
            return;
        };
        if Command::new("which")
            .arg("kwin_wayland")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| !s.success())
            .unwrap_or(true)
        {
            return;
        }

        let sock_name = format!("pane-test-fi-{}", std::process::id());
        let sock_path = PathBuf::from(&runtime_dir).join(&sock_name);
        let _ = std::fs::remove_file(&sock_path);

        let child = Command::new("kwin_wayland")
            .args([
                "--virtual",
                "--width",
                "800",
                "--height",
                "600",
                "--scale",
                "1",
                "--socket",
                &sock_name,
            ])
            .env("KWIN_WAYLAND_NO_PERMISSION_CHECKS", "1")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated kwin_wayland --virtual");

        struct ChildGuard {
            child: std::process::Child,
            sock_path: PathBuf,
        }
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_file(&self.sock_path);
                let _ = std::fs::remove_file(self.sock_path.with_extension("lock"));
            }
        }
        let _guard = ChildGuard {
            child,
            sock_path: sock_path.clone(),
        };

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut fake_input = None;
        while Instant::now() < deadline {
            if sock_path.exists() {
                match WaylandFakeInput::connect(&sock_name, 800, 600) {
                    Ok(fi) => {
                        fake_input = Some(fi);
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        let mut fi = fake_input.expect("connect & authenticate org_kde_kwin_fake_input");
        fi.handle_pointer_move(1, 32768, 32768).unwrap();
        fi.handle_pointer_button(2, 32768, 32768, MouseButton::Left, true)
            .unwrap();
        fi.handle_pointer_button(3, 32768, 32768, MouseButton::Left, false)
            .unwrap();
        fi.handle_scroll(4, 0, -120, true).unwrap();
        fi.handle_key(5, 30 /* KEY_A */, true).unwrap();
        fi.handle_key(6, 30 /* KEY_A */, false).unwrap();
        fi.type_text("naïve 日本 🚀").unwrap();
        fi.release_all().unwrap();
        // Roundtrip verifies KWin accepted every fake_input request with zero protocol errors!
        fi.roundtrip()
            .expect("isolated kwin_wayland accepted all fake_input requests cleanly");
        drop(fi);
    }
}
