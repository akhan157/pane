//! Desktop Duplication: hands out the screen when it changed, and says where.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pane_proto::DamageRect;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
    DXGI_RATIONAL,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::Interface;

use super::convert::Turn;
use super::{GpuImage, now_us, ticks_us};
use crate::frame::{
    CapturedCursor, CapturedCursorBitmap, CapturedFrame, CapturedPixels, OutputLayout, PixelFormat,
    ScreenInfo,
};

/// How soon a request to stop is noticed while the screen is still.
const WAIT_MS: u32 = 100;
/// The lock screen and administrator prompts belong to another desktop. Until they are gone, how
/// often to look.
const RETRY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Self {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(0) as u32,
            height: (r.bottom - r.top).max(0) as u32,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub name: String,
    pub rect: Rect,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
}

/// Monitors that show the desktop, the main one first.
pub fn outputs() -> Result<Vec<Output>> {
    let mut found = Vec::new();
    // SAFETY: plain queries on objects that live long enough.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let name = String::from_utf16_lossy(&desc.DeviceName);
                let name = name.trim_end_matches('\0').trim_start_matches(r"\\.\");
                found.push(Output {
                    name: name.to_string(),
                    rect: desc.DesktopCoordinates.into(),
                    adapter: adapter.clone(),
                    output: output.cast()?,
                });
            }
        }
    }
    // The main one is where the coordinates begin.
    found.sort_by_key(|o| (o.rect.x, o.rect.y) != (0, 0));
    Ok(found)
}

/// The one of that name, or else the main one.
pub fn pick(name: Option<&str>) -> Result<Output> {
    let mut outputs = outputs()?;
    outputs.retain(|o| !super::extra::is_extra(o));
    let at = outputs
        .iter()
        .position(|o| name == Some(o.name.as_str()))
        .unwrap_or(0);
    if outputs.is_empty() {
        bail!("No monitor is connected to this PC.");
    }
    Ok(outputs.swap_remove(at))
}

fn desktop() -> Rect {
    // SAFETY: only reads settings.
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        }
    }
}

fn duplicate(device: &ID3D11Device, output: &Output) -> windows::core::Result<Duplication> {
    // SAFETY: both belong to the same graphics card.
    let duplication = unsafe { output.output.DuplicateOutput(device)? };
    // SAFETY: a plain query.
    let desc = unsafe { duplication.GetDesc() };
    Ok(Duplication {
        duplication,
        mode: (desc.ModeDesc.Width, desc.ModeDesc.Height),
        refresh: desc.ModeDesc.RefreshRate,
        turn: match desc.Rotation {
            DXGI_MODE_ROTATION_ROTATE90 => Turn::Quarter,
            DXGI_MODE_ROTATION_ROTATE180 => Turn::Half,
            DXGI_MODE_ROTATION_ROTATE270 => Turn::ThreeQuarters,
            _ => Turn::None,
        },
        size: (output.rect.width, output.rect.height),
        held: false,
    })
}

struct Duplication {
    duplication: IDXGIOutputDuplication,
    mode: (u32, u32),
    refresh: DXGI_RATIONAL,
    turn: Turn,
    /// As one sees it.
    size: (u32, u32),
    held: bool,
}

impl Duplication {
    /// The changed screen, or `None` if nothing changed for a while.
    fn next(
        &mut self,
    ) -> windows::core::Result<Option<(DXGI_OUTDUPL_FRAME_INFO, Option<ID3D11Texture2D>)>> {
        self.release()?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: released again before the next call.
        match unsafe {
            self.duplication
                .AcquireNextFrame(WAIT_MS, &mut info, &mut resource)
        } {
            Ok(()) => self.held = true,
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(err) => return Err(err),
        }
        let texture = match resource {
            // Without a time only the pointer moved.
            Some(resource) if info.LastPresentTime != 0 => Some(resource.cast()?),
            _ => None,
        };
        Ok(Some((info, texture)))
    }

    fn release(&mut self) -> windows::core::Result<()> {
        if std::mem::take(&mut self.held) {
            // SAFETY: held since `next`.
            unsafe { self.duplication.ReleaseFrame()? };
        }
        Ok(())
    }

    /// Where the screen changed. Everything, if that is not known.
    fn damage(&self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Vec<DamageRect> {
        let size = info.TotalMetadataBufferSize;
        let mut damage = Vec::new();
        let read = || -> windows::core::Result<()> {
            let mut moves =
                vec![DXGI_OUTDUPL_MOVE_RECT::default(); size as usize / MOVE_SIZE as usize + 1];
            let mut dirty = vec![RECT::default(); size as usize / RECT_SIZE as usize + 1];
            let mut len = 0;
            // SAFETY: the sizes are those of the buffers.
            unsafe {
                self.duplication.GetFrameMoveRects(
                    moves.len() as u32 * MOVE_SIZE,
                    moves.as_mut_ptr(),
                    &mut len,
                )?;
                moves.truncate((len / MOVE_SIZE) as usize);
                self.duplication.GetFrameDirtyRects(
                    dirty.len() as u32 * RECT_SIZE,
                    dirty.as_mut_ptr(),
                    &mut len,
                )?;
                dirty.truncate((len / RECT_SIZE) as usize);
            }
            let moved = moves.iter().map(|m| m.DestinationRect);
            let raw = self.turn.back().size(self.size);
            let changed = moved.chain(dirty.iter().copied()).map(damage_rect);
            damage.extend(changed.map(|area| self.turn.area(area, raw)));
            Ok(())
        };
        const MOVE_SIZE: u32 = size_of::<DXGI_OUTDUPL_MOVE_RECT>() as u32;
        const RECT_SIZE: u32 = size_of::<RECT>() as u32;
        let mut read = read;
        if let Err(err) = read() {
            debug!("Windows does not say what changed: {err}");
            damage = vec![self.everything()];
        }
        damage
    }

    fn everything(&self) -> DamageRect {
        DamageRect {
            x: 0,
            y: 0,
            width: self.size.0 as u16,
            height: self.size.1 as u16,
        }
    }

    fn pointer_shape(&self, size: u32) -> windows::core::Result<PointerShape> {
        let mut data = vec![0u8; size as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut len = 0;
        // SAFETY: the size is that of the buffer.
        unsafe {
            self.duplication.GetFramePointerShape(
                size,
                data.as_mut_ptr().cast(),
                &mut len,
                &mut info,
            )?;
        }
        Ok(PointerShape::new(&info, &data))
    }
}

fn damage_rect(r: RECT) -> DamageRect {
    let r = Rect::from(r);
    DamageRect {
        x: r.x.max(0) as u16,
        y: r.y.max(0) as u16,
        width: r.width as u16,
        height: r.height as u16,
    }
}

/// The pointer as BGRA.
struct PointerShape {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    hotspot: (i32, i32),
}

impl PointerShape {
    fn new(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> Self {
        const MONOCHROME: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        const MASKED: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        let (width, pitch) = (info.Width as usize, info.Pitch as usize);
        // One picture says where to leave the screen alone, the one below it what to flip there.
        let height = if info.Type == MONOCHROME {
            info.Height as usize / 2
        } else {
            info.Height as usize
        };
        let mut pixels = vec![0u8; width * height * 4];
        let mut flips = vec![false; width * height];
        for y in 0..height {
            for x in 0..width {
                let at = y * width + x;
                let pixel = if info.Type == MONOCHROME {
                    let bit = |row: usize| {
                        let byte = data.get(row * pitch + x / 8).copied().unwrap_or(0);
                        byte & (0x80 >> (x % 8)) != 0
                    };
                    match (bit(y), bit(y + height)) {
                        (false, false) => [0, 0, 0, 255],
                        (false, true) => [255; 4],
                        (true, false) => [0; 4],
                        (true, true) => {
                            flips[at] = true;
                            [0, 0, 0, 255]
                        }
                    }
                } else {
                    let from = y * pitch + x * 4;
                    let p = data
                        .get(from..from + 4)
                        .map_or([0; 4], |p| [p[0], p[1], p[2], p[3]]);
                    match (info.Type == MASKED, p) {
                        (false, p) => p,
                        (true, [b, g, r, 0]) => [b, g, r, 255],
                        (true, [0, 0, 0, _]) => [0; 4],
                        (true, _) => {
                            flips[at] = true;
                            [0, 0, 0, 255]
                        }
                    }
                };
                pixels[at * 4..][..4].copy_from_slice(&pixel);
            }
        }
        // What flips the screen is visible on any color. The phone cannot do that, so it is drawn
        // black with a white edge.
        for y in 0..height {
            for x in 0..width {
                let near = |dx: isize, dy: isize| {
                    let (Some(x), Some(y)) = (x.checked_add_signed(dx), y.checked_add_signed(dy))
                    else {
                        return false;
                    };
                    x < width && y < height && flips[y * width + x]
                };
                let at = (y * width + x) * 4;
                if pixels[at + 3] == 0 && (-1..=1).any(|dy| (-1..=1).any(|dx| near(dx, dy))) {
                    pixels[at..][..4].copy_from_slice(&[255; 4]);
                }
            }
        }
        Self {
            pixels,
            width: width as u32,
            height: height as u32,
            hotspot: (info.HotSpot.x, info.HotSpot.y),
        }
    }
}

pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    pub fn start(
        output: &Output,
        mut on_frame: impl FnMut(&CapturedFrame<'_>) + Send + 'static,
        on_ended: impl FnOnce() + Send + 'static,
    ) -> Result<(Self, ScreenInfo)> {
        let mut device = None;
        // SAFETY: a new device on the graphics card the monitor is connected to.
        unsafe {
            D3D11CreateDevice(
                &output.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .context("open the graphics card")?;
        }
        let device = device.context("no graphics card")?;
        if let Ok(threads) = device.cast::<ID3D11Multithread>() {
            // The encoder uses it from its own thread.
            // SAFETY: a plain setting.
            let _ = unsafe { threads.SetMultithreadProtected(true) };
        }
        let mut duplication = duplicate(&device, output).context("show the screen of this PC")?;
        let (mode, turn, hz) = (duplication.mode, duplication.turn, duplication.refresh);
        let (rect, all) = (output.rect, desktop());
        let info = ScreenInfo {
            logical_width: rect.width,
            logical_height: rect.height,
            physical_width: rect.width,
            physical_height: rect.height,
            layout: OutputLayout {
                output_x: rect.x,
                output_y: rect.y,
                output_w: rect.width,
                output_h: rect.height,
                desktop_min_x: all.x,
                desktop_min_y: all.y,
                desktop_w: all.width,
                desktop_h: all.height,
            },
            refresh_mhz: match hz.Numerator * 1000 / hz.Denominator.max(1) {
                0 => 60_000,
                mhz => mhz,
            },
        };
        info!(
            output = output.name,
            width = rect.width,
            height = rect.height,
            ?turn,
            "Showing a monitor"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let output = output.clone();
        let thread = thread::Builder::new()
            .name("pane-capture".into())
            .spawn(move || {
                let mut pointer = Pointer::default();
                let mut seq = 0;
                let mut whole = true;
                while !stopped.load(Ordering::SeqCst) {
                    match step(
                        &mut duplication,
                        &mut pointer,
                        &mut seq,
                        &mut whole,
                        &mut on_frame,
                    ) {
                        Ok(()) => continue,
                        Err(err) => debug!("Lost the screen: {err}"),
                    }
                    // Another desktop is in front, or the monitor changed.
                    drop(duplication);
                    let again = loop {
                        if stopped.load(Ordering::SeqCst) {
                            return;
                        }
                        if desktop() != all {
                            break None;
                        }
                        match duplicate(&device, &output) {
                            Ok(again) => break Some(again),
                            Err(err) if err.code() == DXGI_ERROR_DEVICE_REMOVED => break None,
                            Err(_) => thread::sleep(RETRY),
                        }
                    };
                    match again.filter(|a| (a.mode, a.turn) == (mode, turn)) {
                        Some(again) => duplication = again,
                        None => {
                            warn!("The monitor changed or went away");
                            return on_ended();
                        }
                    }
                    whole = true;
                }
            })
            .context("spawn capture")?;
        let capture = Self {
            stop,
            thread: Some(thread),
        };
        Ok((capture, info))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Pointer {
    /// Top left corner of the picture.
    at: (i32, i32),
    visible: bool,
    shape: Option<PointerShape>,
}

/// Waits for one change and passes it on.
fn step(
    duplication: &mut Duplication,
    pointer: &mut Pointer,
    seq: &mut u64,
    whole: &mut bool,
    on_frame: &mut impl FnMut(&CapturedFrame<'_>),
) -> windows::core::Result<()> {
    let Some((info, texture)) = duplication.next()? else {
        return Ok(());
    };
    let new_shape = info.PointerShapeBufferSize > 0;
    if new_shape {
        pointer.shape = Some(duplication.pointer_shape(info.PointerShapeBufferSize)?);
    }
    let moved = info.LastMouseUpdateTime != 0;
    if moved {
        pointer.at = (
            info.PointerPosition.Position.x,
            info.PointerPosition.Position.y,
        );
        pointer.visible = info.PointerPosition.Visible.as_bool();
    }
    let hotspot = pointer.shape.as_ref().map_or((0, 0), |s| s.hotspot);
    let cursor = (moved || new_shape).then(|| CapturedCursor {
        id: 1,
        x: pointer.at.0 + hotspot.0,
        y: pointer.at.1 + hotspot.1,
        hotspot_x: hotspot.0 as i16,
        hotspot_y: hotspot.1 as i16,
        visible: pointer.visible,
        bitmap: pointer
            .shape
            .as_ref()
            .filter(|_| new_shape)
            .map(|s| CapturedCursorBitmap {
                format: PixelFormat::Bgra,
                width: s.width as u16,
                height: s.height as u16,
                stride: s.width as usize * 4,
                pixels: &s.pixels,
            }),
    });
    let damage = match &texture {
        Some(_) if std::mem::take(whole) => vec![duplication.everything()],
        Some(_) => duplication.damage(&info),
        None => Vec::new(),
    };
    *seq += 1;
    let capture_us = match info.LastPresentTime {
        0 => now_us(),
        ticks => ticks_us(ticks),
    };
    on_frame(&CapturedFrame {
        capture_us,
        pts_ns: capture_us * 1000,
        seq: *seq,
        width: duplication.size.0,
        height: duplication.size.1,
        format: PixelFormat::Bgrx,
        pixels: texture.as_ref().map_or(CapturedPixels::None, |texture| {
            CapturedPixels::Gpu(GpuImage {
                turn: duplication.turn,
                texture,
            })
        }),
        has_damage_meta: true,
        damage,
        cursor,
    });
    // Windows collects changes while a frame is held, so it goes back at once.
    drop(texture);
    duplication.release()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_colored_pointers_stay_visible() {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 8,
            Height: 6,
            Pitch: 1,
            ..Default::default()
        };
        // Leave alone everywhere, flip only the pixel in the middle row at x = 3.
        let shape = PointerShape::new(&info, &[255, 255, 255, 0, 0b0001_0000, 0]);
        assert_eq!((shape.width, shape.height), (8, 3));
        let pixel = |x: usize, y: usize| &shape.pixels[(y * 8 + x) * 4..][..4];
        assert_eq!(pixel(3, 1), [0, 0, 0, 255]);
        assert_eq!(pixel(2, 0), [255; 4]);
        assert_eq!(pixel(4, 2), [255; 4]);
        assert_eq!(pixel(6, 1), [0; 4]);
    }
}
