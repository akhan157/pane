use anyhow::{Context, Result};
use pane_proto::{ControlMessage, Datagram};

/// Compresses raw RGBA8888 cursor pixels using zstd (fast level 3).
pub fn compress_cursor_rgba(rgba: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(rgba, 3).context("compress cursor")
}

/// Converts PipeWire cursor bitmap (BGRA/BGRx/RGBA/RGBx) with arbitrary stride into packed RGBA8888.
pub fn convert_cursor_to_rgba(
    src: &[u8],
    width: u16,
    height: u16,
    stride: usize,
    is_bgra: bool,
    opaque_alpha: bool,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let row_start = y * stride;
        if row_start + w * 4 > src.len() {
            break;
        }
        let src_row = &src[row_start..row_start + w * 4];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let i = x * 4;
            let (r, g, b, a) = if is_bgra {
                (src_row[i + 2], src_row[i + 1], src_row[i], src_row[i + 3])
            } else {
                (src_row[i], src_row[i + 1], src_row[i + 2], src_row[i + 3])
            };
            dst_row[i] = r;
            dst_row[i + 1] = g;
            dst_row[i + 2] = b;
            dst_row[i + 3] = if opaque_alpha { 255 } else { a };
        }
    }
    out
}

/// Heuristic detector for text I-beam cursors (used by Android to trigger keyboard on tap).
///
/// Inspects visible alpha bounding box, aspect ratio, vertical center stem density,
/// horizontal symmetry, and hotspot position (near vertical center rather than top-left tip).
pub fn detect_text_ibeam(
    rgba: &[u8],
    width: u16,
    height: u16,
    hotspot_x: i16,
    hotspot_y: i16,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return false;
    }

    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    let mut opaque_count = 0usize;

    for y in 0..h {
        for x in 0..w {
            let alpha = rgba[(y * w + x) * 4 + 3];
            if alpha >= 64 {
                opaque_count += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }

    if opaque_count < 10 || min_x > max_x || min_y > max_y {
        return false;
    }

    let bbox_w = max_x - min_x + 1;
    let bbox_h = max_y - min_y + 1;

    // I-beam is noticeably taller than wide (typically 2:1 to 4:1)
    if bbox_h < 12 || bbox_h * 10 < bbox_w * 15 {
        return false;
    }

    let center_x = (min_x + max_x) as f32 * 0.5;
    let center_y = (min_y + max_y) as f32 * 0.5;

    // Hotspot on an I-beam is near the horizontal & vertical middle, never the top-left tip
    let hx = hotspot_x as f32;
    let hy = hotspot_y as f32;
    if (hx - center_x).abs() > (bbox_w as f32 * 0.45).max(3.0) {
        return false;
    }
    if (hy - center_y).abs() > (bbox_h as f32 * 0.35).max(3.0) {
        return false;
    }

    // Check continuous vertical stem through center_x and horizontal balance (center of mass)
    let cx = center_x.round() as usize;
    let mut stem_rows = 0usize;
    let mut sum_x: f64 = 0.0;

    for y in min_y..=max_y {
        let mut has_stem = false;
        for x in min_x..=max_x {
            let alpha = rgba[(y * w + x) * 4 + 3];
            if alpha >= 64 {
                if x.abs_diff(cx) <= 2 {
                    has_stem = true;
                }
                sum_x += x as f64;
            }
        }
        if has_stem {
            stem_rows += 1;
        }
    }

    // At least 75% of rows must have stem pixels near center_x
    if stem_rows * 4 < bbox_h * 3 {
        return false;
    }

    // Horizontally balanced around bbox center (arrow pointers skew heavily toward one side)
    let mean_x = (sum_x / opaque_count as f64) as f32;
    if (mean_x - center_x).abs() > (bbox_w as f32 * 0.18).max(1.0) {
        return false;
    }

    // Compute per-row visible horizontal span across the cursor's vertical bounding box.
    let mut row_spans = Vec::with_capacity(bbox_h);
    for y in min_y..=max_y {
        let mut rmin = w;
        let mut rmax = 0usize;
        for x in min_x..=max_x {
            if rgba[(y * w + x) * 4 + 3] >= 64 {
                rmin = rmin.min(x);
                rmax = rmax.max(x);
            }
        }
        let span = if rmin <= rmax { rmax - rmin + 1 } else { 0 };
        row_spans.push(span);
    }

    // Middle third should be narrower than full serif width (or uniformly thin stem <= 6px)
    let third = (bbox_h / 3).max(1);
    let mid_slice = &row_spans[third..bbox_h.saturating_sub(third).max(third + 1).min(bbox_h)];
    let mid_max_span = mid_slice.iter().copied().max().unwrap_or(0);
    let mid_min_span = mid_slice
        .iter()
        .copied()
        .filter(|&s| s > 0)
        .min()
        .unwrap_or(mid_max_span);

    if !(mid_max_span <= 6 || mid_max_span * 10 <= bbox_w * 7) {
        return false;
    }

    // Reject pointed vertical resize arrows (e.g. KDE Breeze `↕` / `ns-resize`):
    // A resize arrow tapers to a narrow 1–3 px tip at the very top/bottom rows and flares
    // wider 3–6 rows inward into triangular arrowheads, whereas a real I-beam has its
    // widest horizontal serifs right at the extreme top and bottom 1–2 rows.
    let end_zone = (bbox_h / 3).clamp(3, bbox_h);
    let top_zone = &row_spans[..end_zone];
    let bot_zone = &row_spans[bbox_h - end_zone..];

    let top_tip = top_zone.first().copied().unwrap_or(0);
    let top_peak = top_zone.iter().copied().max().unwrap_or(0);
    let top_peak_idx = top_zone.iter().position(|&s| s == top_peak).unwrap_or(0);

    let bot_tip = bot_zone.last().copied().unwrap_or(0);
    let bot_peak = bot_zone.iter().copied().max().unwrap_or(0);
    let bot_peak_from_end = bot_zone
        .iter()
        .rev()
        .position(|&s| s == bot_peak)
        .unwrap_or(0);

    let max_serif_inset = (bbox_h / 10).clamp(2, 4);
    let top_has_flare = top_peak >= mid_min_span + 2;
    let bot_has_flare = bot_peak >= mid_min_span + 2;

    if top_has_flare && (top_tip * 10 < top_peak * 6 || top_peak_idx > max_serif_inset) {
        return false;
    }
    if bot_has_flare && (bot_tip * 10 < bot_peak * 6 || bot_peak_from_end > max_serif_inset) {
        return false;
    }

    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeUpdate {
    pub shape_id: u32,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    pub is_text_ibeam: bool,
    pub rgba_zstd: Vec<u8>,
}

impl CursorShapeUpdate {
    pub fn into_control_message(self) -> ControlMessage {
        ControlMessage::CursorShape {
            shape_id: self.shape_id,
            width: self.width,
            height: self.height,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
            is_text_ibeam: self.is_text_ibeam,
            rgba_zstd: self.rgba_zstd,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosUpdate {
    pub seq: u64,
    pub norm_x: u16,
    pub norm_y: u16,
    pub shape_id: u32,
    pub visible: bool,
}

impl CursorPosUpdate {
    pub fn into_datagram(self) -> Datagram {
        Datagram::CursorSync {
            seq: self.seq,
            norm_x: self.norm_x,
            norm_y: self.norm_y,
            shape_id: self.shape_id,
            visible: self.visible,
        }
    }
}

/// Tracks cursor bitmap deduplication and normalized screen coordinates.
pub struct CursorTracker {
    next_shape_id: u32,
    next_seq: u64,
    last_shape_hash: Option<u64>,
    current_shape_id: u32,
    last_pos: Option<(u16, u16, u32, bool)>,
}

impl Default for CursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorTracker {
    pub fn new() -> Self {
        Self {
            next_shape_id: 1,
            next_seq: 1,
            last_shape_hash: None,
            current_shape_id: 0,
            last_pos: None,
        }
    }

    pub fn normalize_coord(pos: i32, extent: u32) -> u16 {
        if extent <= 1 {
            return 0;
        }
        let clamped = pos.clamp(0, (extent - 1) as i32) as u64;
        ((clamped * 65535) / (extent as u64 - 1)).min(65535) as u16
    }

    /// Processes a cursor update from PipeWire `SPA_META_Cursor`.
    /// Returns `(Option<CursorShapeUpdate>, Option<CursorPosUpdate>)`.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        x: i32,
        y: i32,
        screen_w: u32,
        screen_h: u32,
        visible: bool,
        bitmap_rgba: Option<(&[u8], u16, u16, i16, i16)>,
    ) -> Result<(Option<CursorShapeUpdate>, Option<CursorPosUpdate>)> {
        let mut shape_event = None;

        if let Some((rgba, w, h, hx, hy)) = bitmap_rgba
            && w > 0
            && h > 0
            && !rgba.is_empty()
        {
            let hash = hash_cursor_shape(w, h, hx, hy, rgba);
            if self.last_shape_hash != Some(hash) {
                let shape_id = self.next_shape_id;
                self.next_shape_id = self.next_shape_id.wrapping_add(1).max(1);
                self.last_shape_hash = Some(hash);
                self.current_shape_id = shape_id;

                let is_text_ibeam = detect_text_ibeam(rgba, w, h, hx, hy);
                let rgba_zstd = compress_cursor_rgba(rgba)?;
                shape_event = Some(CursorShapeUpdate {
                    shape_id,
                    width: w,
                    height: h,
                    hotspot_x: hx,
                    hotspot_y: hy,
                    is_text_ibeam,
                    rgba_zstd,
                });
            }
        }

        let norm_x = Self::normalize_coord(x, screen_w);
        let norm_y = Self::normalize_coord(y, screen_h);
        let state = (norm_x, norm_y, self.current_shape_id, visible);
        let pos_event = if self.last_pos != Some(state) || shape_event.is_some() {
            self.last_pos = Some(state);
            let seq = self.next_seq;
            self.next_seq += 1;
            Some(CursorPosUpdate {
                seq,
                norm_x,
                norm_y,
                shape_id: self.current_shape_id,
                visible,
            })
        } else {
            None
        };

        Ok((shape_event, pos_event))
    }
}

fn hash_cursor_shape(w: u16, h: u16, hx: i16, hy: i16, rgba: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in w
        .to_le_bytes()
        .into_iter()
        .chain(h.to_le_bytes())
        .chain(hx.to_le_bytes())
        .chain(hy.to_le_bytes())
        .chain(rgba.iter().copied())
    {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ibeam_bitmap() -> (Vec<u8>, u16, u16, i16, i16) {
        let w = 24usize;
        let h = 24usize;
        let mut rgba = vec![0u8; w * h * 4];
        let set = |buf: &mut [u8], x: usize, y: usize| {
            let i = (y * w + x) * 4;
            buf[i] = 255;
            buf[i + 1] = 255;
            buf[i + 2] = 255;
            buf[i + 3] = 255;
        };
        // Top & bottom serifs
        for x in 8..=16 {
            set(&mut rgba, x, 2);
            set(&mut rgba, x, 3);
            set(&mut rgba, x, 20);
            set(&mut rgba, x, 21);
        }
        // Central vertical stem
        for y in 2..=21 {
            set(&mut rgba, 12, y);
        }
        (rgba, w as u16, h as u16, 12, 12)
    }

    fn make_arrow_bitmap() -> (Vec<u8>, u16, u16, i16, i16) {
        let w = 24usize;
        let h = 24usize;
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..18 {
            for x in 0..=y.min(12) {
                let i = (y * w + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        (rgba, w as u16, h as u16, 0, 0)
    }

    fn make_ns_resize_bitmap() -> (Vec<u8>, u16, u16, i16, i16) {
        // Synthetic vertical resize cursor `↕` (`ns-resize`): tall, centered hotspot,
        // horizontally symmetric vertical stem, pointed triangular arrowheads at top & bottom.
        let w = 24usize;
        let h = 24usize;
        let mut rgba = vec![0u8; w * h * 4];
        let mut set_span = |y: usize, half: usize| {
            for x in (12 - half)..=(12 + half) {
                let i = (y * w + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        };
        // Top arrowhead tapering from 1 px at y=2 to 9 px at y=6
        set_span(2, 0);
        set_span(3, 1);
        set_span(4, 2);
        set_span(5, 3);
        set_span(6, 4);
        // Central stem
        for y in 7..=16 {
            set_span(y, 1);
        }
        // Bottom arrowhead tapering from 9 px at y=17 to 1 px at y=21
        set_span(17, 4);
        set_span(18, 3);
        set_span(19, 2);
        set_span(20, 1);
        set_span(21, 0);
        (rgba, w as u16, h as u16, 12, 12)
    }

    fn make_breeze_outlined_ibeam_bitmap() -> (Vec<u8>, u16, u16, i16, i16) {
        // Matches KDE Breeze 24x24 `text` cursor spans: [5, 6, 5, 3..3, 5, 6, 5]
        let w = 24usize;
        let h = 24usize;
        let mut rgba = vec![0u8; w * h * 4];
        let spans = [5usize, 6, 5, 3, 3, 3, 3, 3, 3, 3, 3, 3, 5, 6, 5];
        for (idx, &span) in spans.iter().enumerate() {
            let y = 4 + idx;
            let start = 12 - span / 2;
            for x in start..start + span {
                let i = (y * w + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        (rgba, w as u16, h as u16, 12, 11)
    }

    #[test]
    fn zstd_cursor_roundtrip() {
        use std::io::Read;
        let (rgba, _, _, _, _) = make_ibeam_bitmap();
        let compressed = compress_cursor_rgba(&rgba).unwrap();
        assert!(compressed.len() < rgba.len());
        // With the library the phone uses.
        let mut restored = Vec::new();
        ruzstd::decoding::StreamingDecoder::new(compressed.as_slice())
            .unwrap()
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, rgba);
    }

    #[test]
    fn ibeam_detection_distinguishes_arrow_and_ns_resize() {
        let (ibeam, w, h, hx, hy) = make_ibeam_bitmap();
        assert!(detect_text_ibeam(&ibeam, w, h, hx, hy));

        let (breeze_ibeam, bw, bh, bhx, bhy) = make_breeze_outlined_ibeam_bitmap();
        assert!(detect_text_ibeam(&breeze_ibeam, bw, bh, bhx, bhy));

        let (arrow, aw, ah, ahx, ahy) = make_arrow_bitmap();
        assert!(!detect_text_ibeam(&arrow, aw, ah, ahx, ahy));

        // Vertical resize `↕` cursor MUST NOT trigger text I-beam auto-keyboard!
        let (ns, nw, nh, nhx, nhy) = make_ns_resize_bitmap();
        assert!(!detect_text_ibeam(&ns, nw, nh, nhx, nhy));
    }

    #[test]
    fn ibeam_detection_matches_real_system_breeze_cursors() {
        // Parse Xcursor binary format directly if KDE Breeze cursors are installed
        fn load_xcursor_images(path: &str) -> Vec<(Vec<u8>, u16, u16, i16, i16)> {
            let Ok(data) = std::fs::read(path) else {
                return Vec::new();
            };
            if data.len() < 16 || &data[0..4] != b"Xcur" {
                return Vec::new();
            }
            let header = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
            let ntoc = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
            let mut out = Vec::new();
            for i in 0..ntoc {
                let pos = header + i * 12;
                if pos + 12 > data.len() {
                    break;
                }
                let ctype = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                let cpos = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().unwrap()) as usize;
                if ctype != 0xfffd_0002 || cpos + 36 > data.len() {
                    continue;
                }
                let ch_hdr = u32::from_le_bytes(data[cpos..cpos + 4].try_into().unwrap()) as usize;
                let w = u32::from_le_bytes(data[cpos + 16..cpos + 20].try_into().unwrap());
                let h = u32::from_le_bytes(data[cpos + 20..cpos + 24].try_into().unwrap());
                let hx = u32::from_le_bytes(data[cpos + 24..cpos + 28].try_into().unwrap());
                let hy = u32::from_le_bytes(data[cpos + 28..cpos + 32].try_into().unwrap());
                let px_start = cpos + ch_hdr;
                let px_len = (w as usize) * (h as usize) * 4;
                if px_start + px_len <= data.len() && w >= 24 && h >= 24 {
                    let rgba = convert_cursor_to_rgba(
                        &data[px_start..px_start + px_len],
                        w as u16,
                        h as u16,
                        (w as usize) * 4,
                        true,
                        false,
                    );
                    out.push((rgba, w as u16, h as u16, hx as i16, hy as i16));
                }
            }
            out
        }

        for (rgba, w, h, hx, hy) in
            load_xcursor_images("/usr/share/icons/breeze_cursors/cursors/text")
        {
            assert!(
                detect_text_ibeam(&rgba, w, h, hx, hy),
                "real Breeze `text` cursor ({w}x{h}) should be detected as I-beam"
            );
        }
        for (rgba, w, h, hx, hy) in
            load_xcursor_images("/usr/share/icons/breeze_cursors/cursors/ns-resize")
        {
            assert!(
                !detect_text_ibeam(&rgba, w, h, hx, hy),
                "real Breeze `ns-resize` cursor ({w}x{h}) MUST NOT be detected as I-beam"
            );
        }
    }

    #[test]
    fn tracker_deduplicates_shapes_and_normalizes_coords() {
        let (ibeam, w, h, hx, hy) = make_ibeam_bitmap();
        let mut tracker = CursorTracker::new();

        let (s1, p1) = tracker
            .update(960, 540, 1920, 1080, true, Some((&ibeam, w, h, hx, hy)))
            .unwrap();
        let s1 = s1.expect("first shape emitted");
        assert!(s1.is_text_ibeam);
        assert_eq!(s1.shape_id, 1);
        let p1 = p1.expect("first pos emitted");
        assert_eq!(p1.shape_id, 1);
        assert!(p1.norm_x > 32000 && p1.norm_x < 33500);

        // Same shape + same position => no duplicate events
        let (s2, p2) = tracker
            .update(960, 540, 1920, 1080, true, Some((&ibeam, w, h, hx, hy)))
            .unwrap();
        assert!(s2.is_none());
        assert!(p2.is_none());

        // Move cursor only => pos event without re-sending bitmap
        let (s3, p3) = tracker
            .update(1919, 1079, 1920, 1080, true, Some((&ibeam, w, h, hx, hy)))
            .unwrap();
        assert!(s3.is_none());
        let p3 = p3.expect("moved pos emitted");
        assert_eq!(p3.norm_x, 65535);
        assert_eq!(p3.norm_y, 65535);
    }
}
