//! The test page. Everything visible is a function of the frame number, so the receiving side can
//! redraw the exact original and measure how much quality was lost.

use fontdue::{Font, FontSettings};

pub const BLOCK: usize = 16;
pub const COLS: usize = 32;
/// Two rows of 32 bits.
pub const CODE_H: usize = BLOCK * 2;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// One character every 100 ms.
    Type,
    /// A second of smooth scrolling, then a pause.
    Scroll,
    /// A completely different page every second.
    Pages,
}

impl Kind {
    pub fn parse(s: &str) -> Self {
        match s {
            "type" => Kind::Type,
            "scroll" => Kind::Scroll,
            "pages" => Kind::Pages,
            _ => panic!("unknown scene {s}"),
        }
    }

    /// Milliseconds to wait before drawing frame `n`; `None` means the next display refresh.
    pub fn pause_before(self, n: u32) -> Option<u64> {
        match self {
            Kind::Type => Some(100),
            Kind::Scroll => n.is_multiple_of(60).then_some(700),
            Kind::Pages => Some(1000),
        }
    }
}

pub struct Scene {
    pub w: usize,
    pub h: usize,
    kind: Kind,
    /// XRGB, `w` wide, several screens tall.
    page: Vec<u32>,
    page_h: usize,
    glyphs: Vec<(fontdue::Metrics, Vec<u8>)>,
}

const LINE: usize = 34;

impl Scene {
    pub fn new(w: usize, h: usize, kind: Kind) -> Self {
        let load = |p: &str| {
            Font::from_bytes(std::fs::read(p).unwrap(), FontSettings::default()).unwrap()
        };
        let sans = load("/usr/share/fonts/noto/NotoSans-Regular.ttf");
        let mono = load("/usr/share/fonts/noto/NotoSansMono-Regular.ttf");
        let page_h = LINE * 400;
        let mut page = vec![0xfbfbfd; w * page_h];
        let words = [
            "latency", "the", "window", "of", "compile", "a", "remote", "desktop", "and", "typing",
            "browser", "function", "return", "Pane", "quality", "to", "scrolling", "is", "text",
        ];
        let mut seed = 7u32;
        let mut rnd = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as usize
        };
        for line in 0..page_h / LINE {
            let y = line * LINE;
            if line % 23 < 4 {
                // A picture-like band.
                for yy in y..y + LINE {
                    for x in w / 8..w * 7 / 8 {
                        let v = ((x * 5 + line * 91) ^ (yy * 3)) as u32;
                        page[yy * w + x] =
                            ((v & 0xff) << 16) | (((v >> 1) & 0xff) << 8) | ((x * 255 / w) as u32);
                    }
                }
                continue;
            }
            let (font, size, color) = match line % 7 {
                0 => (&sans, 28.0, 0x1a57c2),
                1..=4 => (&sans, 21.0, 0x222222),
                _ => (&mono, 20.0, 0x0a6b3d),
            };
            let mut x = 40.0;
            while (x as usize) < w - 260 {
                for ch in words[rnd() % words.len()].chars().chain(" ".chars()) {
                    let (m, bmp) = font.rasterize(ch, size);
                    blit(&mut page, w, x as usize, y + 25, &m, &bmp, color);
                    x += m.advance_width;
                }
            }
        }
        let glyphs = (b'a'..=b'z').map(|c| mono.rasterize(c as char, 24.0)).collect();
        Self { w, h, kind, page, page_h, glyphs }
    }

    /// Draws frame `n` stamped with `time_us`. Returns the damaged rectangle (y, height).
    pub fn draw(&self, n: u32, time_us: u64, out: &mut [u32]) -> (usize, usize) {
        let (w, h) = (self.w, self.h);
        let top = match self.kind {
            Kind::Type => 0,
            Kind::Scroll => (n as usize * 23) % (self.page_h - h),
            Kind::Pages => (n as usize * 1777) % (self.page_h - h),
        };
        out[..w * h].copy_from_slice(&self.page[top * w..(top + h) * w]);
        let mut damage = (0, h);
        if self.kind == Kind::Type {
            // Everything typed so far, in a text box in the middle of the page.
            let per_line = (w - 160) / 15;
            let lines = 10;
            let cell = n as usize % (per_line * lines);
            let y0 = h / 2;
            for row in out[y0 * w..(y0 + lines * LINE + 20) * w].chunks_mut(w) {
                row[60..w - 60].fill(0xffffff);
            }
            for i in 0..=cell {
                let (m, bmp) = &self.glyphs[(i * 7 + n as usize / (per_line * lines)) % 26];
                let (x, y) = (80 + i % per_line * 15, y0 + 30 + i / per_line * LINE);
                blit(out, w, x, y, m, bmp, 0x101010);
            }
            let line = cell / per_line;
            damage = (y0 + line * LINE, LINE * 2);
        }
        let code = encode(n, time_us);
        for (y, row) in out[..CODE_H * w].chunks_mut(w).enumerate() {
            for (x, px) in row[..COLS * BLOCK].iter_mut().enumerate() {
                let bit = y / BLOCK * COLS + x / BLOCK;
                *px = if code >> bit & 1 == 1 { 0xffffff } else { 0 };
            }
        }
        damage
    }
}

fn blit(px: &mut [u32], w: usize, x: usize, base: usize, m: &fontdue::Metrics, bmp: &[u8], c: u32) {
    for (i, &a) in bmp.iter().enumerate() {
        let xx = x as i32 + m.xmin + (i % m.width) as i32;
        let yy = base as i32 - m.ymin - m.height as i32 + (i / m.width) as i32;
        if a == 0 || xx < 0 || yy < 0 || xx as usize >= w {
            continue;
        }
        let Some(p) = px.get_mut(yy as usize * w + xx as usize) else { continue };
        let mix = |s: u32| {
            let (old, new) = (*p >> s & 0xff, c >> s & 0xff);
            ((old * (255 - a as u32) + new * a as u32) / 255) << s
        };
        *p = mix(0) | mix(8) | mix(16);
    }
}

/// 40 bits of time, 16 of frame number, 8 of check sum.
fn encode(n: u32, time_us: u64) -> u64 {
    let v = (time_us & 0xff_ffff_ffff) | ((n as u64 & 0xffff) << 40);
    v | check(v) << 56
}

fn check(v: u64) -> u64 {
    v.to_le_bytes()[..7].iter().fold(0x5au8, |a, b| a.rotate_left(3) ^ b) as u64
}

/// Reads `(frame number, time)` back from a decoded luma plane.
pub fn read(y: &[u8], stride: usize) -> Option<(u32, u64)> {
    let mut v = 0u64;
    for bit in 0..64 {
        let (cx, cy) = (bit % COLS * BLOCK + BLOCK / 2, bit / COLS * BLOCK + BLOCK / 2);
        let sum: u32 = [(0, 0), (2, 0), (0, 2), (2, 2)]
            .iter()
            .map(|(dx, dy)| y[(cy + dy) * stride + cx + dx] as u32)
            .sum();
        v |= u64::from(sum > 4 * 126) << bit;
    }
    let body = v & 0xff_ffff_ffff_ffff;
    (check(body) == v >> 56).then_some(((body >> 40) as u32, body & 0xff_ffff_ffff))
}

/// Limited-range BT.709 luma, which is what both hosts are asked to produce.
pub fn luma(p: u32) -> f32 {
    let (r, g, b) = ((p >> 16 & 255) as f32, (p >> 8 & 255) as f32, (p & 255) as f32);
    16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0
}

pub fn now_us() -> u64 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}
