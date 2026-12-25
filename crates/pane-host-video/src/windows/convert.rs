//! From the colors of the screen to those of video, on the processor. BT.709 in limited range with
//! the brightness curve left alone, as on Linux.

use pane_proto::DamageRect;

/// Brightness of every pixel, then the two color values of every four.
pub struct Nv12 {
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

fn luma([b, g, r]: [i32; 3]) -> u8 {
    // 219/255 of 0.2126, 0.7152 and 0.0722, in 1/65536.
    ((r * 11966 + g * 40254 + b * 4064 + (16 << 16) + (1 << 15)) >> 16) as u8
}

fn chroma([b, g, r]: [i32; 3]) -> [u8; 2] {
    // From the sum of four pixels.
    let (half, middle) = (1 << 17, 128 << 18);
    [
        ((-6596 * r - 22189 * g + 28785 * b + middle + half) >> 18) as u8,
        ((28785 * r - 26145 * g - 2640 * b + middle + half) >> 18) as u8,
    ]
}

impl Nv12 {
    pub fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as usize, height as usize);
        Self {
            data: vec![0; width * height * 3 / 2],
            width,
            height,
        }
    }

    /// Converts the part of the picture `area` touches. `bgrx` is as large as the picture or, for
    /// odd sizes, one short.
    pub fn update(&mut self, bgrx: &[u8], stride: usize, size: (u32, u32), area: DamageRect) {
        let (src_w, src_h) = (size.0 as usize, size.1 as usize);
        if src_w == 0 || src_h == 0 || area.width == 0 || area.height == 0 {
            return;
        }
        let x0 = area.x as usize & !1;
        let y0 = area.y as usize & !1;
        let x1 = (area.x as usize + area.width as usize)
            .next_multiple_of(2)
            .min(self.width);
        let y1 = (area.y as usize + area.height as usize)
            .next_multiple_of(2)
            .min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let width = self.width;
        let (lumas, chromas) = self.data.split_at_mut(width * self.height);
        let fast_x1 = x1.min(src_w & !1);
        for y in (y0..y1).step_by(2) {
            let sy0 = y.min(src_h - 1);
            let sy1 = (y + 1).min(src_h - 1);
            let row0 = &bgrx[sy0 * stride..];
            let row1 = &bgrx[sy1 * stride..];
            let (luma0, rest) = lumas[y * width..].split_at_mut(width);
            let luma1 = &mut rest[..width];
            let chroma_row = &mut chromas[(y / 2) * width..];

            let mut x = x0;
            while x < fast_x1 {
                let off = x * 4;
                let p00 = [row0[off], row0[off + 1], row0[off + 2]].map(i32::from);
                let p01 = [row0[off + 4], row0[off + 5], row0[off + 6]].map(i32::from);
                let p10 = [row1[off], row1[off + 1], row1[off + 2]].map(i32::from);
                let p11 = [row1[off + 4], row1[off + 5], row1[off + 6]].map(i32::from);
                luma0[x] = luma(p00);
                luma0[x + 1] = luma(p01);
                luma1[x] = luma(p10);
                luma1[x + 1] = luma(p11);
                let sum = [
                    p00[0] + p01[0] + p10[0] + p11[0],
                    p00[1] + p01[1] + p10[1] + p11[1],
                    p00[2] + p01[2] + p10[2] + p11[2],
                ];
                let uv = chroma(sum);
                chroma_row[x] = uv[0];
                chroma_row[x + 1] = uv[1];
                x += 2;
            }
            while x < x1 {
                let sx0 = x.min(src_w - 1) * 4;
                let sx1 = (x + 1).min(src_w - 1) * 4;
                let p00 = [row0[sx0], row0[sx0 + 1], row0[sx0 + 2]].map(i32::from);
                let p01 = [row0[sx1], row0[sx1 + 1], row0[sx1 + 2]].map(i32::from);
                let p10 = [row1[sx0], row1[sx0 + 1], row1[sx0 + 2]].map(i32::from);
                let p11 = [row1[sx1], row1[sx1 + 1], row1[sx1 + 2]].map(i32::from);
                luma0[x] = luma(p00);
                luma0[x + 1] = luma(p01);
                luma1[x] = luma(p10);
                luma1[x + 1] = luma(p11);
                let sum = [
                    p00[0] + p01[0] + p10[0] + p11[0],
                    p00[1] + p01[1] + p10[1] + p11[1],
                    p00[2] + p01[2] + p10[2] + p11[2],
                ];
                let uv = chroma(sum);
                chroma_row[x] = uv[0];
                chroma_row[x + 1] = uv[1];
                x += 2;
            }
        }
    }
}

/// Clockwise. Windows hands out the picture of a turned monitor as the monitor gets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Turn {
    pub fn back(self) -> Self {
        match self {
            Self::Quarter => Self::ThreeQuarters,
            Self::ThreeQuarters => Self::Quarter,
            other => other,
        }
    }

    /// Of a picture this large before.
    pub fn size(self, (width, height): (u32, u32)) -> (u32, u32) {
        match self {
            Self::None | Self::Half => (width, height),
            Self::Quarter | Self::ThreeQuarters => (height, width),
        }
    }

    /// Where `area` of a picture of `size` ends up. Parts outside of it are left out.
    pub fn area(self, area: DamageRect, size: (u32, u32)) -> DamageRect {
        let (w, h) = (size.0 as u16, size.1 as u16);
        let (x, y) = (area.x.min(w), area.y.min(h));
        let (width, height) = (area.width.min(w - x), area.height.min(h - y));
        let (right, bottom) = (w - x - width, h - y - height);
        let (x, y, width, height) = match self {
            Self::None => (x, y, width, height),
            Self::Quarter => (bottom, x, height, width),
            Self::Half => (right, bottom, width, height),
            Self::ThreeQuarters => (y, right, height, width),
        };
        DamageRect {
            x,
            y,
            width,
            height,
        }
    }

    /// Turns `area` of a picture of `size`, and puts it into `to`, which has no gaps between rows.
    pub fn copy(
        self,
        from: &[u8],
        stride: usize,
        size: (u32, u32),
        area: DamageRect,
        to: &mut [u8],
    ) {
        let (w, h) = (size.0 as usize, size.1 as usize);
        let new_stride = self.size(size).0 as usize * 4;
        let area = Self::None.area(area, size);
        let (left, top) = (area.x as usize, area.y as usize);
        for y in top..top + area.height as usize {
            let row = &from[y * stride + left * 4..][..area.width as usize * 4];
            for (x, pixel) in (left..).zip(row.as_chunks::<4>().0) {
                let (x, y) = match self {
                    Self::None => (x, y),
                    Self::Quarter => (h - 1 - y, x),
                    Self::Half => (w - 1 - x, h - 1 - y),
                    Self::ThreeQuarters => (y, w - 1 - x),
                };
                to[y * new_stride + x * 4..][..4].copy_from_slice(pixel);
            }
        }
    }
}

/// Shrinks the part of `bgrx` overlapping `area` into `out` (width `to.0`, tightly packed BGRX),
/// returning the destination rectangle that was updated.
pub fn shrink_area(
    bgrx: &[u8],
    stride: usize,
    from: (u32, u32),
    to: (u32, u32),
    area: DamageRect,
    out: &mut [u8],
) -> DamageRect {
    let (fw, fh, tw, th) = (
        from.0 as usize,
        from.1 as usize,
        to.0 as usize,
        to.1 as usize,
    );
    if fw == 0 || fh == 0 || tw == 0 || th == 0 || area.width == 0 || area.height == 0 {
        return DamageRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    let ax0 = (area.x as usize).min(fw);
    let ay0 = (area.y as usize).min(fh);
    let ax1 = (ax0 + area.width as usize).min(fw);
    let ay1 = (ay0 + area.height as usize).min(fh);
    if ax0 >= ax1 || ay0 >= ay1 {
        return DamageRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    let dx0 = (ax0 * tw / fw).min(tw);
    let dy0 = (ay0 * th / fh).min(th);
    let dx1 = (ax1 * tw).div_ceil(fw).min(tw);
    let dy1 = (ay1 * th).div_ceil(fh).min(th);
    for y in dy0..dy1 {
        let row_start = y * fh / th;
        let row_end = ((y + 1) * fh).div_ceil(th).min(fh);
        let row_count = row_end - row_start;
        let out_row = &mut out[y * tw * 4..(y + 1) * tw * 4];
        for x in dx0..dx1 {
            let col_start = x * fw / tw;
            let col_end = ((x + 1) * fw).div_ceil(tw).min(fw);
            let mut sum0 = 0u32;
            let mut sum1 = 0u32;
            let mut sum2 = 0u32;
            for row in row_start..row_end {
                let src_row = &bgrx[row * stride..];
                for column in col_start..col_end {
                    let off = column * 4;
                    sum0 += u32::from(src_row[off]);
                    sum1 += u32::from(src_row[off + 1]);
                    sum2 += u32::from(src_row[off + 2]);
                }
            }
            let count = (row_count * (col_end - col_start)) as u32;
            let half = count / 2;
            let dst = x * 4;
            out_row[dst] = ((sum0 + half) / count) as u8;
            out_row[dst + 1] = ((sum1 + half) / count) as u8;
            out_row[dst + 2] = ((sum2 + half) / count) as u8;
            out_row[dst + 3] = 255;
        }
    }
    DamageRect {
        x: dx0 as u16,
        y: dy0 as u16,
        width: (dx1 - dx0) as u16,
        height: (dy1 - dy0) as u16,
    }
}

/// A smaller picture, each pixel the mean of what it covers.
#[cfg(test)]
pub fn shrink(bgrx: &[u8], stride: usize, from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let mut out = vec![255; to.0 as usize * to.1 as usize * 4];
    let all = DamageRect {
        x: 0,
        y: 0,
        width: from.0 as u16,
        height: from.1 as u16,
    };
    shrink_area(bgrx, stride, from, to, all, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u16, y: u16, width: u16, height: u16) -> DamageRect {
        DamageRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn colors_are_those_of_the_standard() {
        for (bgr, want) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([128, 128, 128], [126, 128, 128]),
            ([0, 0, 255], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([255, 0, 0], [32, 240, 118]),
        ] {
            let four = [bgr[0], bgr[1], bgr[2], 0].repeat(4);
            let mut nv12 = Nv12::new(2, 2);
            nv12.update(&four, 8, (2, 2), rect(0, 0, 2, 2));
            let [y, u, v] = want;
            assert_eq!(nv12.data, [y, y, y, y, u, v], "{bgr:?}");
        }
    }

    #[test]
    fn only_the_changed_part_is_touched() {
        let white = vec![255u8; 8 * 8 * 4];
        let mut nv12 = Nv12::new(8, 8);
        nv12.update(&white, 32, (8, 8), rect(3, 3, 2, 1));
        let changed: Vec<_> = (0..64).filter(|i| nv12.data[*i] != 0).collect();
        assert_eq!(changed, [18, 19, 20, 21, 26, 27, 28, 29]);
        // Reaches past the edge: must not panic.
        nv12.update(&white[..7 * 32], 32, (7, 7), rect(6, 6, 9, 9));
    }

    #[test]
    fn turned_pictures_stand_upright() {
        // Pixels numbered by row: 1 2 3 / 4 5 6, with a gap after each row.
        let from: Vec<u8> = [1, 2, 3, 0, 4, 5, 6, 0]
            .iter()
            .flat_map(|n| [*n; 4])
            .collect();
        for (turn, want) in [
            (Turn::None, [1, 2, 3, 4, 5, 6]),
            (Turn::Quarter, [4, 1, 5, 2, 6, 3]),
            (Turn::Half, [6, 5, 4, 3, 2, 1]),
            (Turn::ThreeQuarters, [3, 6, 2, 5, 1, 4]),
        ] {
            let turned = |area| {
                let mut to = vec![0; 24];
                turn.copy(&from, 16, (3, 2), area, &mut to);
                to.chunks(4).map(|p| p[0]).collect::<Vec<_>>()
            };
            // Reaching past the edge does no harm.
            assert_eq!(turned(rect(0, 0, 9, 9)), want, "{turn:?}");
            let part = rect(1, 0, 2, 1);
            let new = turn.area(part, (3, 2));
            let width = turn.size((3, 2)).0 as u16;
            for (i, n) in turned(part).into_iter().enumerate() {
                let (x, y) = (i as u16 % width, i as u16 / width);
                let inside = (new.x..new.x + new.width).contains(&x)
                    && (new.y..new.y + new.height).contains(&y);
                assert_eq!(n, if inside { want[i] } else { 0 }, "{turn:?} at {x}, {y}");
            }
            assert_eq!(turn.back().area(new, turn.size((3, 2))), part);
        }
    }

    #[test]
    fn smaller_pictures_are_the_mean() {
        let row = [[0u8, 0, 0, 0], [100, 100, 100, 0]].concat().repeat(2);
        let small = shrink(&row.repeat(4), 16, (4, 4), (2, 2));
        assert_eq!(small, [50, 50, 50, 255].repeat(4));
    }

    #[test]
    fn shrinking_one_changed_area_matches_a_whole_shrink() {
        for (from, to, area) in [
            ((16, 12), (8, 6), rect(5, 3, 4, 3)),
            ((15, 11), (10, 8), rect(3, 2, 5, 4)),
        ] {
            let stride = from.0 as usize * 4;
            let mut src: Vec<u8> = (0..(from.0 * from.1 * 4) as usize)
                .map(|i| (i.wrapping_mul(29) % 251) as u8)
                .collect();
            let mut full_scaled = shrink(&src, stride, from, to);
            let mut inc_nv12 = Nv12::new(to.0, to.1);
            inc_nv12.update(
                &full_scaled,
                to.0 as usize * 4,
                to,
                rect(0, 0, to.0 as u16, to.1 as u16),
            );

            // Mutate only `area` in `src`.
            for y in area.y..area.y + area.height {
                for x in area.x..area.x + area.width {
                    let off = y as usize * stride + x as usize * 4;
                    src[off] ^= 0x5a;
                    src[off + 1] = src[off + 1].wrapping_add(73);
                    src[off + 2] ^= 0xa5;
                }
            }

            let dst = shrink_area(&src, stride, from, to, area, &mut full_scaled);
            inc_nv12.update(&full_scaled, to.0 as usize * 4, to, dst);

            let expected_scaled = shrink(&src, stride, from, to);
            let mut expected_nv12 = Nv12::new(to.0, to.1);
            expected_nv12.update(
                &expected_scaled,
                to.0 as usize * 4,
                to,
                rect(0, 0, to.0 as u16, to.1 as u16),
            );
            assert_eq!(full_scaled, expected_scaled, "{from:?} -> {to:?}");
            assert_eq!(inc_nv12.data, expected_nv12.data, "{from:?} -> {to:?}");
        }
    }
}
