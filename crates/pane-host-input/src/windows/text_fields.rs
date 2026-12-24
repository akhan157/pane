//! Notices when a text field is focused, through what Windows offers to screen readers.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};

use pane_proto::{ControlMessage, InputPurpose};
use tracing::{debug, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Variant::{VARIANT, VariantToBoolean};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Ref, Result, implement};

/// Focus often moves several times in a row, and some programs need a moment to say what has it.
const SETTLE_MS: u32 = 50;

/// Ends when dropped.
pub struct TextFields {
    /// The thread that watches, and its number for Windows.
    worker: Option<(JoinHandle<()>, u32)>,
}

impl TextFields {
    pub fn open_main(
        _socket: Option<PathBuf>,
        on_focus: impl Fn(ControlMessage) + Clone + Send + 'static,
    ) -> Self {
        let (ready, id) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("pane-text-fields".into())
            .spawn(move || {
                if let Err(e) = watch(Box::new(on_focus), &ready) {
                    warn!("Text fields are not noticed: {e}");
                }
            });
        Self {
            // Without a number it has ended already.
            worker: worker.ok().and_then(|w| Some((w, id.recv().ok()?))),
        }
    }

    pub fn open_separate(_name: &str, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self { worker: None }
    }

    pub fn listen(_socket: PathBuf, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self { worker: None }
    }

    /// Text is always typed.
    pub async fn deliver(&self, _: &ControlMessage) -> bool {
        false
    }
}

impl Drop for TextFields {
    fn drop(&mut self) {
        if let Some((worker, id)) = self.worker.take() {
            // SAFETY: plain message. If the thread has ended there is nobody to get it.
            let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            let _ = worker.join();
        }
    }
}

fn watch(on_focus: OnFocus, ready: &mpsc::Sender<u32>) -> Result<()> {
    // SAFETY: everything made here is gone before COM is closed again.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = listen(on_focus, ready);
        CoUninitialize();
        result
    }
}

/// There are two signals, as neither is complete. Programs report their fields, but the first one in
/// a new window may be missed. Windows reports every window, but not what is inside of web pages.
unsafe fn listen(on_focus: OnFocus, ready: &mpsc::Sender<u32>) -> Result<()> {
    // SAFETY: COM is open on this thread.
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        // Sent along with each change, instead of asking the program for one after the other.
        let wanted = automation.CreateCacheRequest()?;
        for property in [
            UIA_RuntimeIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_ClassNamePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsTextPatternAvailablePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_ValueIsReadOnlyPropertyId,
        ] {
            wanted.AddProperty(property)?;
        }
        wanted.AddPattern(UIA_TextPatternId)?;
        let handler: IUIAutomationFocusChangedEventHandler = Handler {
            on_focus: Mutex::new((on_focus, Reported::default())),
        }
        .into();
        automation.AddFocusChangedEventHandler(&wanted, &handler)?;
        let hooks = [EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_FOCUS].map(|event| {
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            SetWinEventHook(event, event, None, Some(window_focused), 0, 0, flags)
        });
        let mut msg = MSG::default();
        // Creates the queue that the number is good for.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = ready.send(GetCurrentThreadId());
        debug!("Watching for text fields");
        look_soon();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message != WM_TIMER {
                continue;
            }
            if let Some(timer) = TIMER.take() {
                let _ = KillTimer(None, timer);
            }
            // Nothing has the focus while a window opens or closes.
            if let Ok(element) = automation.GetFocusedElementBuildCache(&wanted) {
                handler.HandleFocusChangedEvent(&element)?;
            }
        }
        for hook in hooks {
            let _ = UnhookWinEvent(hook);
        }
        automation.RemoveFocusChangedEventHandler(&handler)
    }
}

thread_local! {
    static TIMER: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Called by Windows while the thread waits for messages.
unsafe extern "system" fn window_focused(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    look_soon();
}

/// Asks for what has the focus once, however often this is called meanwhile.
fn look_soon() {
    if TIMER.get().is_none() {
        // SAFETY: arrives as a message on this thread.
        let timer = unsafe { SetTimer(None, 0, SETTLE_MS, None) };
        TIMER.set((timer != 0).then_some(timer));
    }
}

type OnFocus = Box<dyn Fn(ControlMessage) + Send>;

/// What the phone knows.
#[derive(Default)]
struct Reported {
    generation: u32,
    /// Which field has the focus (consoles are all the same), and what it takes.
    field: Option<(FieldId, InputPurpose)>,
}

type FieldId = Vec<i32>;

#[implement(IUIAutomationFocusChangedEventHandler)]
struct Handler {
    on_focus: Mutex<(OnFocus, Reported)>,
}

impl IUIAutomationFocusChangedEventHandler_Impl for Handler_Impl {
    fn HandleFocusChangedEvent(&self, element: Ref<IUIAutomationElement>) -> Result<()> {
        let Some(element) = element.as_ref() else {
            return Ok(());
        };
        // A program that closes meanwhile has no field.
        let field = field(element).unwrap_or_else(|e| {
            debug!("Focus not understood: {e}");
            None
        });
        let mut locked = self.on_focus.lock().unwrap_or_else(|e| e.into_inner());
        let (on_focus, reported) = &mut *locked;
        // Programs often tell the same thing several times.
        if reported.field == field {
            return Ok(());
        }
        debug!(?field, "Text field");
        reported.generation = reported.generation.wrapping_add(1).max(1);
        on_focus(ControlMessage::FocusState {
            focus_generation: reported.generation,
            editable: field.is_some(),
            purpose: field.as_ref().map_or(InputPurpose::Normal, |f| f.1),
            caret_rect: None,
            surrounding_text: None,
        });
        reported.field = field;
        Ok(())
    }
}

/// The text field `element` is, if it is one.
fn field(element: &IUIAutomationElement) -> Result<Option<(FieldId, InputPurpose)>> {
    // SAFETY: only reads what came with the event, and asks for one attribute.
    unsafe {
        let yes = |property| -> Result<bool> {
            let value = element.GetCachedPropertyValue(property)?;
            Ok(VariantToBoolean(&value).is_ok_and(|yes| yes.as_bool()))
        };
        let seen = Seen {
            kind: element.CachedControlType()?,
            terminal: element
                .CachedClassName()?
                .to_string()
                .starts_with("TermControl")
                || front_is_console(),
            password: element.CachedIsPassword()?.as_bool(),
            enabled: element.CachedIsEnabled()?.as_bool(),
            text: yes(UIA_IsTextPatternAvailablePropertyId)?,
            read_only: if yes(UIA_IsValuePatternAvailablePropertyId)? {
                Some(yes(UIA_ValueIsReadOnlyPropertyId)?)
            } else {
                read_only_text(element).ok()
            },
        };
        debug!(?seen, "Focus");
        let Some(purpose) = seen.purpose() else {
            return Ok(None);
        };
        if seen.terminal {
            return Ok(Some((FieldId::new(), purpose)));
        }
        let id = element.GetCachedPropertyValue(UIA_RuntimeIdPropertyId)?;
        Ok(Some((numbers(&id)?, purpose)))
    }
}

/// Programs without a value, such as Word, say it of their text.
unsafe fn read_only_text(element: &IUIAutomationElement) -> Result<bool> {
    // SAFETY: plain calls into the other program, which Windows ends if it hangs.
    unsafe {
        let text: IUIAutomationTextPattern = element.GetCachedPatternAs(UIA_TextPatternId)?;
        let all = text.DocumentRange()?;
        let value = all.GetAttributeValue(UIA_IsReadOnlyAttributeId)?;
        Ok(VariantToBoolean(&value)?.as_bool())
    }
}

fn front_is_console() -> bool {
    let mut name = [0; 32];
    // SAFETY: plain queries.
    let len = unsafe { GetClassNameW(GetForegroundWindow(), &mut name) };
    String::from_utf16_lossy(&name[..len.max(0) as usize]) == "ConsoleWindowClass"
}

fn numbers(list: &VARIANT) -> Result<FieldId> {
    use windows::Win32::System::Variant::{VariantGetElementCount, VariantToInt32Array};
    // SAFETY: the buffer has the size that is given along.
    unsafe {
        let mut numbers = vec![0; VariantGetElementCount(list) as usize];
        let mut count = 0;
        VariantToInt32Array(list, &mut numbers, &mut count)?;
        numbers.truncate(count as usize);
        Ok(numbers)
    }
}

/// What a program says about what has the focus.
#[derive(Debug)]
struct Seen {
    kind: UIA_CONTROLTYPE_ID,
    terminal: bool,
    password: bool,
    enabled: bool,
    /// It has text one can go through, which buttons and lists to choose from do not.
    text: bool,
    /// Not everything says so.
    read_only: Option<bool>,
}

impl Seen {
    fn purpose(&self) -> Option<InputPurpose> {
        // Consoles report their text, then the window around it. Both take what is typed.
        if self.terminal {
            return Some(InputPurpose::Terminal);
        }
        if !self.enabled || self.read_only == Some(true) {
            return None;
        }
        let takes_text = self.kind == UIA_EditControlTypeId
            // Whole documents, and fields that web pages build themselves.
            || self.text && self.read_only == Some(false);
        takes_text.then_some(if self.password {
            InputPurpose::Password
        } else {
            InputPurpose::Normal
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_fields_from_the_rest() {
        let seen = |kind, text, read_only| Seen {
            kind,
            terminal: false,
            password: false,
            enabled: true,
            text,
            read_only,
        };
        let normal = Some(InputPurpose::Normal);
        assert_eq!(seen(UIA_EditControlTypeId, true, None).purpose(), normal);
        let document = |read_only| seen(UIA_DocumentControlTypeId, true, read_only).purpose();
        assert_eq!(document(Some(false)), normal);
        // Web pages.
        assert_eq!(document(Some(true)), None);
        assert_eq!(document(None), None);
        // A list to choose from has a value, but no text.
        let list = seen(UIA_ComboBoxControlTypeId, false, Some(false));
        assert_eq!(list.purpose(), None);
        let password = Seen {
            password: true,
            ..seen(UIA_EditControlTypeId, true, Some(false))
        };
        assert_eq!(password.purpose(), Some(InputPurpose::Password));
        let shell = Seen {
            terminal: true,
            ..seen(UIA_WindowControlTypeId, false, None)
        };
        assert_eq!(shell.purpose(), Some(InputPurpose::Terminal));
    }
}
