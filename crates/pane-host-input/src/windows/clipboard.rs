//! The clipboard of Windows. Images are only fetched when a program pastes them.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::clip::{Copied, CopiedImage, ImageSource, next_image_id};

const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Something is in the queue.
const WAKE: u32 = WM_APP + 1;

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("the clipboard is in use")]
    Busy,
    #[error("Windows has no separate desktops")]
    NoDesktop,
    #[error("clipboard: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("the clipboard is closed")]
    Closed,
}

enum Task {
    Text(String, oneshot::Sender<Result<(), ClipboardError>>),
    Image(ImageSource),
    Stop,
}

type Tasks = Arc<Mutex<VecDeque<Task>>>;

pub struct ClipboardBridge {
    tasks: Tasks,
    window: isize,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardBridge {
    pub fn start() -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        let (copied, events) = mpsc::channel(32);
        let tasks = Tasks::default();
        let (ready, made) = std::sync::mpsc::channel();
        let queue = Arc::clone(&tasks);
        let worker = thread::Builder::new()
            .name("pane-clipboard".into())
            .spawn(move || run(queue, copied, &ready))
            .map_err(|_| ClipboardError::Closed)?;
        let window = made.recv().map_err(|_| ClipboardError::Closed)??;
        let bridge = Self {
            tasks,
            window,
            worker: Some(worker),
        };
        Ok((bridge, events))
    }

    pub fn start_separate(_name: &str) -> Result<(Self, mpsc::Receiver<Copied>), ClipboardError> {
        Err(ClipboardError::NoDesktop)
    }

    fn give(&self, task: Task) -> Result<(), ClipboardError> {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.push_back(task);
        drop(tasks);
        let window = HWND(self.window as *mut _);
        // SAFETY: the window exists as long as the worker, which ends in `drop`.
        unsafe { PostMessageW(Some(window), WAKE, WPARAM(0), LPARAM(0))? };
        Ok(())
    }

    pub async fn set_text(&self, text: String) -> Result<(), ClipboardError> {
        let (done, result) = oneshot::channel();
        self.give(Task::Text(text, done))?;
        result.await.map_err(|_| ClipboardError::Closed)?
    }

    /// Offers an image that is only fetched, once, when a program asks for it.
    pub fn set_image(&self, _mime: String, source: ImageSource) -> Result<(), ClipboardError> {
        self.give(Task::Image(source))
    }
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        if self.give(Task::Stop).is_ok()
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
    }
}

/// What the window works with. Belongs to the worker's thread.
struct State {
    tasks: Tasks,
    copied: mpsc::Sender<Copied>,
    formats: Formats,
    /// The phone's image, until a program asks for it.
    source: Option<ImageSource>,
    fetched: Option<DynamicImage>,
    seen: u32,
}

/// Names programs have agreed on.
#[derive(Clone, Copy)]
struct Formats {
    png: u32,
    /// Set by password managers: not to be looked at, or not to be kept (if it is 0).
    ignore: [u32; 2],
    keep: [u32; 2],
}

impl Formats {
    fn new() -> Self {
        // SAFETY: the names are constant.
        let named = |name: PCWSTR| unsafe { RegisterClipboardFormatW(name) };
        Self {
            png: named(w!("PNG")),
            ignore: [
                named(w!("ExcludeClipboardContentFromMonitorProcessing")),
                named(w!("Clipboard Viewer Ignore")),
            ],
            keep: [
                named(w!("CanIncludeInClipboardHistory")),
                named(w!("CanUploadToCloudClipboard")),
            ],
        }
    }
}

fn run(
    tasks: Tasks,
    copied: mpsc::Sender<Copied>,
    ready: &std::sync::mpsc::Sender<Result<isize, ClipboardError>>,
) {
    let state = Box::into_raw(Box::new(std::cell::RefCell::new(State {
        tasks,
        copied,
        formats: Formats::new(),
        source: None,
        fetched: None,
        // SAFETY: a plain query. What was copied before is old news.
        seen: unsafe { GetClipboardSequenceNumber() },
    })));
    // SAFETY: the state outlives the window, which only this thread uses.
    unsafe {
        let make = || -> windows::core::Result<HWND> {
            let module = HINSTANCE::from(GetModuleHandleW(None)?);
            let class = w!("PaneClipboard");
            // Fails the second time, which is fine.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(handle),
                hInstance: module,
                lpszClassName: class,
                ..Default::default()
            });
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(module),
                None,
            )?;
            SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);
            AddClipboardFormatListener(window)?;
            Ok(window)
        };
        match make() {
            Ok(window) => {
                let _ = ready.send(Ok(window.0 as isize));
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    DispatchMessageW(&message);
                }
            }
            Err(err) => drop(ready.send(Err(err.into()))),
        }
        drop(Box::from_raw(state));
    }
}

extern "system" fn handle(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: set to the state right after the window was made, by the thread that runs this.
    let state = unsafe {
        (GetWindowLongPtrW(window, GWLP_USERDATA) as *const std::cell::RefCell<State>).as_ref()
    };
    match (message, state) {
        (WM_CLIPBOARDUPDATE, Some(state)) => {
            if let Ok(mut state) = state.try_borrow_mut() {
                state.look(window);
            }
        }
        (WAKE, Some(state)) => loop {
            let task = state.try_borrow().ok().and_then(|state| {
                state
                    .tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
            });
            match task {
                Some(Task::Text(text, done)) => {
                    forget(state);
                    let _ = done.send(offer_text(window, &text));
                }
                Some(Task::Image(source)) => {
                    // Clearing the clipboard tells this window to forget the last image, so first.
                    match offer_image(window) {
                        Ok(()) => {
                            forget(state);
                            if let Ok(mut state) = state.try_borrow_mut() {
                                state.source = Some(source);
                            }
                        }
                        Err(err) => debug!("Could not offer the image: {err}"),
                    }
                }
                // SAFETY: the window belongs to this thread.
                Some(Task::Stop) => unsafe {
                    let _ = RemoveClipboardFormatListener(window);
                    let _ = DestroyWindow(window);
                    PostQuitMessage(0);
                    break;
                },
                None => break,
            }
        },
        (WM_RENDERFORMAT, Some(state)) => {
            // The clipboard is open already, by the program that pastes.
            if let Ok(mut state) = state.try_borrow_mut()
                && let Some(data) = state.render(w.0 as u32)
                && let Err(err) = put(w.0 as u32, &data)
            {
                debug!("Could not hand over the image: {err}");
            }
        }
        // SAFETY: passes on what it was given.
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

fn forget(state: &std::cell::RefCell<State>) {
    if let Ok(mut state) = state.try_borrow_mut() {
        state.source = None;
        state.fetched = None;
    }
}

struct Open;

impl Open {
    fn new(window: Option<HWND>) -> Result<Self, ClipboardError> {
        // Others hold it for a moment, above all right after something was copied.
        for _ in 0..25 {
            // SAFETY: closed when this is dropped.
            if unsafe { OpenClipboard(window) }.is_ok() {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(ClipboardError::Busy)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: open since `new`.
        let _ = unsafe { CloseClipboard() };
    }
}

fn has(format: u32) -> bool {
    // SAFETY: a plain query.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// A copy of what is on the clipboard, which has to be open.
fn get(format: u32, max: usize) -> Option<Vec<u8>> {
    // SAFETY: the memory belongs to the clipboard and stays valid while that is open.
    unsafe {
        let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
        let size = GlobalSize(memory);
        let data = GlobalLock(memory).cast::<u8>();
        if data.is_null() {
            return None;
        }
        let copy = (size <= max).then(|| std::slice::from_raw_parts(data, size).to_vec());
        let _ = GlobalUnlock(memory);
        copy
    }
}

/// Puts `data` on the clipboard, which has to be open.
fn put(format: u32, data: &[u8]) -> windows::core::Result<()> {
    // SAFETY: the memory is large enough. It belongs to Windows afterwards, unless that fails.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1))?;
        let to = GlobalLock(memory).cast::<u8>();
        if to.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
        let _ = GlobalUnlock(memory);
        if let Err(err) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(err);
        }
    }
    Ok(())
}

fn offer_text(window: HWND, text: &str) -> Result<(), ClipboardError> {
    // Programs expect the line ends of Windows.
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let units = text.encode_utf16().chain([0]);
    let bytes: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
    let _open = Open::new(Some(window))?;
    // SAFETY: open.
    unsafe { EmptyClipboard()? };
    Ok(put(u32::from(CF_UNICODETEXT.0), &bytes)?)
}

fn offer_image(window: HWND) -> Result<(), ClipboardError> {
    let _open = Open::new(Some(window))?;
    // SAFETY: open. No data means that this window is asked once somebody wants it.
    unsafe {
        EmptyClipboard()?;
        for format in [Formats::new().png, u32::from(CF_DIB.0)] {
            // Answers with the data, so with nothing, which looks like a failure.
            let _ = SetClipboardData(format, None);
        }
    }
    Ok(())
}

impl State {
    /// Somebody copied something.
    fn look(&mut self, window: HWND) {
        // SAFETY: plain queries.
        let (now, owner) = unsafe { (GetClipboardSequenceNumber(), GetClipboardOwner()) };
        if now == self.seen {
            return;
        }
        self.seen = now;
        if owner.is_ok_and(|owner| owner == window) {
            return;
        }
        self.source = None;
        self.fetched = None;
        if let Some(copied) = self.read(now)
            && self.copied.try_send(copied).is_err()
        {
            debug!("Nobody takes what was copied");
        }
    }

    fn read(&self, number: u32) -> Option<Copied> {
        let formats = self.formats;
        if formats.ignore.into_iter().any(has) {
            debug!("Skipping a clipboard entry marked as secret");
            return None;
        }
        let text = u32::from(CF_UNICODETEXT.0);
        let _open = Open::new(None).ok()?;
        let private =
            |format| has(format) && get(format, 4096).is_none_or(|d| d.iter().all(|b| *b == 0));
        if formats.keep.into_iter().any(private) {
            debug!("Skipping a clipboard entry marked as private");
            return None;
        }
        if has(text) {
            let text = text_from(&get(text, MAX_TEXT_BYTES * 2)?);
            return (!text.is_empty()).then_some(Copied::Text(text));
        }
        if !has(formats.png) && !has(u32::from(CF_DIB.0)) {
            return None;
        }
        Some(Copied::Image(CopiedImage {
            id: next_image_id(),
            mime: "image/png".into(),
            read: Arc::new(move || read_image(number, formats.png)),
        }))
    }

    /// The phone's image the way a program wants it.
    fn render(&mut self, format: u32) -> Option<Vec<u8>> {
        if self.fetched.is_none() {
            let data = self.source.take()?()?;
            self.fetched = image::load_from_memory(&data)
                .inspect_err(|err| debug!("Not an image: {err}"))
                .ok();
        }
        let image = self.fetched.as_ref()?;
        if format == self.formats.png {
            png(image)
        } else {
            dib(image)
        }
    }
}

/// The image that was copied as number `number`, as PNG, unless something else was copied since.
fn read_image(number: u32, png_format: u32) -> Option<Vec<u8>> {
    let (data, ready) = {
        let _open = Open::new(None).ok()?;
        // SAFETY: a plain query.
        if unsafe { GetClipboardSequenceNumber() } != number {
            return None;
        }
        match has(png_format)
            .then(|| get(png_format, MAX_IMAGE_BYTES))
            .flatten()
        {
            Some(png) => (png, true),
            None => (get(u32::from(CF_DIB.0), 1 << 30)?, false),
        }
    };
    let png = if ready { data } else { png(&from_dib(&data)?)? };
    (png.len() <= MAX_IMAGE_BYTES).then_some(png)
}

fn text_from(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks();
    let units = pairs.iter().map(|b| u16::from_le_bytes(*b));
    let units: Vec<u16> = units.take_while(|unit| *unit != 0).collect();
    let mut text = String::from_utf16_lossy(&units).replace("\r\n", "\n");
    if text.len() > MAX_TEXT_BYTES {
        text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES));
    }
    text
}

fn png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// What every program can paste: a BMP file without the header of the file. It knows no
/// transparency, so that becomes white.
fn dib(image: &DynamicImage) -> Option<Vec<u8>> {
    let image = image.to_rgba8();
    let flat = RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [r, g, b, a] = image.get_pixel(x, y).0.map(u32::from);
        Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a) + 127) / 255) as u8))
    });
    let mut out = Cursor::new(Vec::new());
    flat.write_to(&mut out, ImageFormat::Bmp).ok()?;
    Some(out.into_inner().split_off(14))
}

fn from_dib(data: &[u8]) -> Option<DynamicImage> {
    let decoder = image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(data));
    let image = decoder.and_then(DynamicImage::from_decoder);
    // Whatever is in the place for transparency, programs do not mean it.
    image
        .inspect_err(|err| debug!("Could not read the copied image: {err}"))
        .ok()
        .map(|image| image.into_rgb8().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn picture() -> DynamicImage {
        RgbImage::from_fn(31, 17, |x, y| Rgb([x as u8 * 8, y as u8 * 15, 200])).into()
    }

    #[test]
    fn pictures_survive_the_format_of_windows() {
        let back = from_dib(&dib(&picture()).unwrap()).unwrap();
        assert_eq!(back.to_rgb8(), picture().to_rgb8());
    }

    #[test]
    fn text_ends_at_the_zero() {
        let bytes: Vec<u8> = "a\r\nü🎉\0rest"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(text_from(&bytes), "a\nü🎉");
    }

    /// Changes the clipboard of whoever runs it.
    #[tokio::test]
    #[ignore = "uses the real clipboard"]
    async fn live_clipboard_both_ways() {
        let soon = Duration::from_secs(5);
        let text_format = u32::from(CF_UNICODETEXT.0);
        let formats = Formats::new();
        let copy = |items: &[(u32, Vec<u8>)]| {
            let _open = Open::new(None).unwrap();
            // SAFETY: open.
            unsafe { EmptyClipboard().unwrap() };
            for (format, data) in items {
                put(*format, data).unwrap();
            }
        };
        let utf16 = |text: &str| -> Vec<u8> {
            text.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        let (bridge, mut events) = ClipboardBridge::start().unwrap();

        copy(&[(text_format, utf16("from pc ✓"))]);
        let got = tokio::time::timeout(soon, events.recv()).await.unwrap();
        assert!(matches!(got, Some(Copied::Text(t)) if t == "from pc ✓"));

        copy(&[(text_format, utf16("secret")), (formats.ignore[0], vec![1])]);
        copy(&[
            (text_format, utf16("secret")),
            (formats.keep[0], vec![0; 4]),
        ]);
        copy(&[(u32::from(CF_DIB.0), dib(&picture()).unwrap())]);
        // The secrets were passed over.
        let got = tokio::time::timeout(soon, events.recv()).await.unwrap();
        let Some(Copied::Image(copied)) = got else {
            panic!("no image");
        };
        let image = image::load_from_memory(&(copied.read)().unwrap()).unwrap();
        assert_eq!(image.to_rgb8(), picture().to_rgb8());

        bridge
            .set_text("from phone ✓\nline 2".into())
            .await
            .unwrap();
        assert!((copied.read)().is_none(), "something else was copied");
        {
            let _open = Open::new(None).unwrap();
            assert_eq!(
                get(text_format, 1000).unwrap(),
                utf16("from phone ✓\r\nline 2")
            );
        }

        let asked = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&asked);
        let source = move || {
            count.fetch_add(1, Ordering::SeqCst);
            png(&picture())
        };
        bridge
            .set_image("image/png".into(), Arc::new(source))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 0, "only when pasted");
        for _ in 0..2 {
            let _open = Open::new(None).unwrap();
            let pasted = from_dib(&get(u32::from(CF_DIB.0), 1 << 20).unwrap()).unwrap();
            assert_eq!(pasted.to_rgb8(), picture().to_rgb8());
            assert!(get(formats.png, 1 << 20).is_some());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(events.try_recv().is_err(), "ours is not announced back");
        drop(bridge);
        copy(&[(text_format, utf16("end"))]);
    }
}
