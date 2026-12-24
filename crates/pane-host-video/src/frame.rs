//! What a screen capture delivers, in terms every system shares.

use pane_proto::DamageRect;

use crate::system::GpuImage;

/// Values as in `pw_capture.h` and `vaapi_encode.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Unknown = 0,
    Bgrx = 1,
    Bgra = 2,
    Rgbx = 3,
    Rgba = 4,
    Nv12 = 5,
}

impl PixelFormat {
    pub fn is_bgra_order(self) -> bool {
        matches!(self, PixelFormat::Bgrx | PixelFormat::Bgra)
    }

    pub fn is_opaque_alpha(self) -> bool {
        matches!(self, PixelFormat::Bgrx | PixelFormat::Rgbx)
    }
}

/// Captured output logical rectangle within the combined compositor desktop bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLayout {
    pub output_x: i32,
    pub output_y: i32,
    pub output_w: u32,
    pub output_h: u32,
    pub desktop_min_x: i32,
    pub desktop_min_y: i32,
    pub desktop_w: u32,
    pub desktop_h: u32,
}

impl OutputLayout {
    pub fn single(logical_width: u32, logical_height: u32) -> Self {
        let w = logical_width.max(1);
        let h = logical_height.max(1);
        Self {
            output_x: 0,
            output_y: 0,
            output_w: w,
            output_h: h,
            desktop_min_x: 0,
            desktop_min_y: 0,
            desktop_w: w,
            desktop_h: h,
        }
    }
}

/// What capturing a screen turned out to deliver.
#[derive(Debug, Clone)]
pub struct ScreenInfo {
    pub logical_width: u32,
    pub logical_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub layout: OutputLayout,
    pub refresh_mhz: u32,
}

#[derive(Debug, Clone, Copy)]
pub enum CapturedPixels<'a> {
    None,
    /// Still on the GPU. Only the encoder of the same system looks inside.
    Gpu(GpuImage<'a>),
    Cpu {
        data: &'a [u8],
        stride: u32,
    },
}

/// The cursor, which travels separately from the picture.
#[derive(Debug, Clone, Copy)]
pub struct CapturedCursor<'a> {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    pub visible: bool,
    pub bitmap: Option<CapturedCursorBitmap<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct CapturedCursorBitmap<'a> {
    pub format: PixelFormat,
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub pixels: &'a [u8],
}

/// One change of the screen, borrowed for as long as the capture callback runs.
#[derive(Debug)]
pub struct CapturedFrame<'a> {
    pub capture_us: u64,
    pub pts_ns: u64,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: CapturedPixels<'a>,
    pub has_damage_meta: bool,
    pub damage: Vec<DamageRect>,
    pub cursor: Option<CapturedCursor<'a>>,
}

impl<'a> CapturedFrame<'a> {
    /// Returns true if this frame actually carries new video pixel changes
    /// (as opposed to a cursor-only metadata update).
    pub fn has_video_damage(&self) -> bool {
        if matches!(self.pixels, CapturedPixels::None) {
            return false;
        }
        if self.has_damage_meta && self.damage.is_empty() {
            return false;
        }
        true
    }
}

pub fn align_even(v: u32) -> u32 {
    (v + 1) & !1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_meta_filtering_preserves_zero_fps_on_cursor_only_buffers() {
        let frame = CapturedFrame {
            capture_us: 1000,
            pts_ns: 0,
            seq: 1,
            width: 1920,
            height: 1080,
            format: PixelFormat::Bgrx,
            pixels: CapturedPixels::Cpu {
                data: &[0u8; 16],
                stride: 16,
            },
            has_damage_meta: true,
            damage: vec![], // KWin cursor-only update -> 0 video damage
            cursor: None,
        };
        assert!(!frame.has_video_damage());

        let frame_with_dmg = CapturedFrame {
            damage: vec![DamageRect {
                x: 10,
                y: 20,
                width: 32,
                height: 16,
            }],
            ..frame
        };
        assert!(frame_with_dmg.has_video_damage());
    }
}
