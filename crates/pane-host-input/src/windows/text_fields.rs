//! Notices when a text field is focused, through what Windows offers to screen readers.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::thread;

use pane_proto::{ControlMessage, InputPurpose};
use pane_secure_desktop::Shown;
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

/// Browsers and other programs do more work while someone asks for this, so it is only done while
/// [`Watching`] exists.
pub struct TextFields {
    reports: Option<Arc<Mutex<Reports>>>,
    watcher: Mutex<Weak<Watcher>>,
}

/// Ends the watching when the last one is dropped.
pub struct Watching {
    _watcher: Option<Arc<Watcher>>,
}

/// The thread that watches.
struct Watcher {
    /// Which one it is, as the one before may still be ending.
    number: u32,
    /// Its number for Windows.
    thread: u32,
    reports: Arc<Mutex<Reports>>,
    /// The lock screen says nothing to programs of the user.
    _apart: Arc<dyn Fn(Shown) + Send + Sync>,
}

impl TextFields {
    pub fn open_main(
        _socket: Option<PathBuf>,
        on_focus: impl Fn(ControlMessage) + Clone + Send + 'static,
    ) -> Self {
        Self {
            reports: Some(Arc::new(Mutex::new(Reports::new(Box::new(on_focus))))),
            watcher: Mutex::default(),
        }
    }

    pub fn open_separate(_name: &str, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self {
            reports: None,
            watcher: Mutex::default(),
        }
    }

    pub fn listen(_socket: PathBuf, _: impl Fn(ControlMessage) + Send + 'static) -> Self {
        Self {
            reports: None,
            watcher: Mutex::default(),
        }
    }

    /// Text is always typed.
    pub async fn deliver(&self, _: &ControlMessage) -> bool {
        false
    }

    /// Fields are reported as long as the result is kept.
    pub fn watch(&self) -> Watching {
        let mut current = lock(&self.watcher);
        let watcher = current
            .upgrade()
            .or_else(|| Watcher::start(self.reports.as_ref()?).map(Arc::new));
        *current = watcher.as_ref().map(Arc::downgrade).unwrap_or_default();
        Watching { _watcher: watcher }
    }
}

impl Watcher {
    fn start(reports: &Arc<Mutex<Reports>>) -> Option<Self> {
        let number = {
            let mut reports = lock(reports);
            reports.watcher += 1;
            // Another device may be there now, or the same one with a number from long ago.
            reports.tell(None, InputPurpose::Normal);
            reports.watcher
        };
        let (ready, thread) = mpsc::channel();
        let handler = Handler {
            number,
            reports: Arc::clone(reports),
        };
        thread::Builder::new()
            .name("pane-text-fields".into())
            .spawn(move || {
                if let Err(e) = watch(handler, &ready) {
                    warn!("Text fields are not noticed: {e}");
                }
            })
            .ok()?;
        // Without a number it has ended already.
        let thread = thread.recv().ok()?;
        let apart = {
            let reports = Arc::clone(reports);
            move |shown| lock(&reports).apart(number, shown, thread)
        };
        let apart = pane_secure_desktop::watch(apart);
        loop {
            // It may change right now, and the newest has to come last.
            let shown = pane_secure_desktop::shown();
            apart(shown);
            if pane_secure_desktop::shown() == shown {
                break;
            }
        }
        Some(Self {
            number,
            thread,
            reports: Arc::clone(reports),
            _apart: apart,
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: plain message. If the thread has ended there is nobody to get it.
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let mut reports = lock(&self.reports);
        // Nobody may be told later about a field that had the focus back then.
        if reports.watcher == self.number {
            reports.shown = Shown::Desktop;
        }
        reports.report(self.number, None);
        if reports.watcher == self.number {
            reports.watcher += 1;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn watch(handler: Handler, ready: &mpsc::Sender<u32>) -> Result<()> {
    // SAFETY: everything made here is gone before COM is closed again.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = listen(handler, ready);
        CoUninitialize();
        result
    }
}

/// There are two signals, as neither is complete. Programs report their fields, but the first one in
/// a new window may be missed. Windows reports every window, but not what is inside of web pages.
unsafe fn listen(handler: Handler, ready: &mpsc::Sender<u32>) -> Result<()> {
    // SAFETY: COM is open on this thread.
    unsafe {
        let mut msg = MSG::default();
        // Creates the queue that the number is good for.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = ready.send(GetCurrentThreadId());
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
        let handler: IUIAutomationFocusChangedEventHandler = handler.into();
        automation.AddFocusChangedEventHandler(&wanted, &handler)?;
        let hooks = [EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_FOCUS].map(|event| {
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            SetWinEventHook(event, event, None, Some(window_focused), 0, 0, flags)
        });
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

/// The desktop in front, and the number of the first field since it is.
static FRONT: Mutex<(u32, Shown)> = Mutex::new((0, Shown::Desktop));

/// Which desktop text was written for that belongs to `generation`. `None` if that is gone.
pub fn written_for(generation: u32) -> Option<Shown> {
    let (since, shown) = *lock(&FRONT);
    // Counts on from the beginning at some point.
    ((generation.wrapping_sub(since) as i32) >= 0).then_some(shown)
}

/// Tells what has the focus, and what was told last.
struct Reports {
    on_focus: OnFocus,
    /// The only one that may report.
    watcher: u32,
    generation: u32,
    /// What was told last about the desktop in front.
    shown: Shown,
    /// Which field has the focus (consoles are all the same), and what it takes.
    field: Option<(FieldId, InputPurpose)>,
    /// Whether prompts can be answered from the phone. Only the installer changes that, which also
    /// restarts this program.
    prompts_allowed: bool,
}

type FieldId = Vec<i32>;

const ONLY_THERE: &str = "This can only be answered on the PC. To answer such prompts from here, run \
    Pane's installer again and tick \"Administrator prompts\".";

impl Reports {
    fn new(on_focus: OnFocus) -> Self {
        Self {
            on_focus,
            watcher: 0,
            generation: 0,
            shown: Shown::Desktop,
            field: None,
            prompts_allowed: pane_secure_desktop::prompts_allowed(),
        }
    }

    /// The password page has one field, which has the focus. Of prompts only some have one, but if one
    /// has, it is for a password.
    fn apart(&mut self, watcher: u32, shown: Shown, thread: u32) {
        if self.watcher != watcher {
            return;
        }
        match shown {
            Shown::Lock => self.tell(Some(vec![-1]), InputPurpose::Password),
            Shown::Prompt => {
                let notice = (!self.prompts_allowed).then_some(ONLY_THERE);
                self.tell_with(None, InputPurpose::Password, notice);
            }
            Shown::Desktop => {
                self.tell(None, InputPurpose::Normal);
                // Looks again at what has the focus there.
                // SAFETY: plain message.
                let _ = unsafe { PostThreadMessageW(thread, WM_TIMER, WPARAM(0), LPARAM(0)) };
            }
        }
        self.shown = shown;
        *lock(&FRONT) = (self.generation, shown);
    }

    fn report(&mut self, watcher: u32, field: Option<(FieldId, InputPurpose)>) {
        // Programs often tell the same thing several times.
        // The other desktop says nothing, so this is about one that is behind it.
        if self.watcher != watcher || self.field == field || self.shown != Shown::Desktop {
            return;
        }
        match field {
            Some((id, purpose)) => self.tell(Some(id), purpose),
            None => self.tell(None, InputPurpose::Normal),
        }
    }

    fn tell(&mut self, field: Option<FieldId>, purpose: InputPurpose) {
        self.tell_with(field, purpose, None);
    }

    fn tell_with(&mut self, field: Option<FieldId>, purpose: InputPurpose, notice: Option<&str>) {
        debug!(?field, ?purpose, "Text field");
        self.generation = self.generation.wrapping_add(1).max(1);
        (self.on_focus)(ControlMessage::FocusState {
            focus_generation: self.generation,
            editable: field.is_some(),
            purpose,
            caret_rect: None,
            surrounding_text: notice.map(Into::into),
        });
        self.field = field.map(|id| (id, purpose));
    }
}

#[implement(IUIAutomationFocusChangedEventHandler)]
struct Handler {
    number: u32,
    reports: Arc<Mutex<Reports>>,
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
        lock(&self.reports).report(self.number, field);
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
    fn text_belongs_to_the_desktop_it_was_written_for() {
        let mut reports = Reports::new(Box::new(|_| {}));
        let field = |n| Some((vec![n], InputPurpose::Normal));
        reports.watcher = 1;
        reports.generation = u32::MAX - 2;
        reports.apart(1, Shown::Desktop, 0);
        reports.report(1, field(5));
        let document = reports.generation;
        assert_eq!(written_for(document), Some(Shown::Desktop));
        reports.apart(1, Shown::Lock, 0);
        let password = reports.generation;
        assert_eq!(written_for(document), None);
        assert_eq!(written_for(password), Some(Shown::Lock));
        // Something behind it.
        reports.report(1, field(6));
        assert_eq!(reports.generation, password);
        reports.apart(1, Shown::Desktop, 0);
        assert_eq!(written_for(password), None);
        reports.report(1, field(6));
        assert_eq!(written_for(reports.generation), Some(Shown::Desktop));
    }

    #[test]
    fn only_the_current_watcher_reports() {
        let (tx, told) = mpsc::channel();
        let mut reports = Reports::new(Box::new(move |msg| {
            let ControlMessage::FocusState { editable, .. } = msg else {
                panic!("{msg:?}")
            };
            tx.send(editable).unwrap();
        }));
        reports.watcher = 1;
        let field = Some((vec![7], InputPurpose::Normal));
        reports.report(1, field.clone());
        reports.report(1, field.clone());
        reports.report(1, None);
        reports.watcher = 2;
        reports.report(1, field.clone());
        reports.report(2, field);
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [true, false, true]);
    }

    #[test]
    fn says_so_when_a_prompt_cannot_be_answered() {
        let (tx, told) = mpsc::channel();
        let mut reports = Reports::new(Box::new(move |msg| {
            let ControlMessage::FocusState {
                editable,
                surrounding_text,
                ..
            } = msg
            else {
                panic!("{msg:?}")
            };
            tx.send((editable, surrounding_text.is_some())).unwrap();
        }));
        reports.watcher = 1;
        for allowed in [false, true] {
            reports.prompts_allowed = allowed;
            reports.apart(1, Shown::Prompt, 0);
            reports.apart(1, Shown::Desktop, 0);
        }
        reports.apart(1, Shown::Lock, 0);
        assert_eq!(
            told.try_iter().collect::<Vec<_>>(),
            [
                (false, true),
                (false, false),
                (false, false),
                (false, false),
                (true, false)
            ]
        );
    }

    #[test]
    fn watches_while_someone_wants_it() {
        let fields = TextFields::open_main(None, |_| {});
        let current = || lock(&fields.watcher).upgrade().map(|w| w.number);
        assert_eq!(current(), None);
        let (one, two) = (fields.watch(), fields.watch());
        assert_eq!(current(), Some(1));
        drop(one);
        assert_eq!(current(), Some(1));
        drop(two);
        assert_eq!(current(), None);
        let _three = fields.watch();
        assert_eq!(current(), Some(3));
    }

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
