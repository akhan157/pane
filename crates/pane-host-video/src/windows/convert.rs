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
        let x0 = area.x as usize & !1;
        let y0 = area.y as usize & !1;
        let x1 = (area.x as usize + area.width as usize)
            .next_multiple_of(2)
            .min(self.width);
        let y1 = (area.y as usize + area.height as usize)
            .next_multiple_of(2)
            .min(self.height);
        let pixel = |x: usize, y: usize| {
            let at = y.min(src_h - 1) * stride + x.min(src_w - 1) * 4;
            [bgrx[at], bgrx[at + 1], bgrx[at + 2]].map(i32::from)
        };
        let (lumas, chromas) = self.data.split_at_mut(self.width * self.height);
        for y in (y0..y1).step_by(2) {
            for x in (x0..x1).step_by(2) {
                let four = [
                    pixel(x, y),
                    pixel(x + 1, y),
                    pixel(x, y + 1),
                    pixel(x + 1, y + 1),
                ];
                let at = y * self.width + x;
                lumas[at] = luma(four[0]);
                lumas[at + 1] = luma(four[1]);
                lumas[at + self.width] = luma(four[2]);
                lumas[at + self.width + 1] = luma(four[3]);
                let sum = [0, 1, 2].map(|c| four.iter().map(|p| p[c]).sum::<i32>());
                chromas[y / 2 * self.width + x..][..2].copy_from_slice(&chroma(sum));
            }
        }
    }
}

/// A smaller picture, each pixel the mean of what it covers.
pub fn shrink(bgrx: &[u8], stride: usize, from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let (fw, fh, tw, th) = (
        from.0 as usize,
        from.1 as usize,
        to.0 as usize,
        to.1 as usize,
    );
    let mut out = vec![255; tw * th * 4];
    for y in 0..th {
        let rows = y * fh / th..((y + 1) * fh).div_ceil(th).min(fh);
        for x in 0..tw {
            let columns = x * fw / tw..((x + 1) * fw).div_ceil(tw).min(fw);
            let mut sum = [0u32; 3];
            for row in rows.clone() {
                for column in columns.clone() {
                    for (c, sum) in sum.iter_mut().enumerate() {
                        *sum += u32::from(bgrx[row * stride + column * 4 + c]);
                    }
                }
            }
            let count = (rows.len() * columns.len()) as u32;
            for (c, sum) in sum.iter().enumerate() {
                out[(y * tw + x) * 4 + c] = ((sum + count / 2) / count) as u8;
            }
        }
    }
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
    fn smaller_pictures_are_the_mean() {
        let row = [[0u8, 0, 0, 0], [100, 100, 100, 0]].concat().repeat(2);
        let small = shrink(&row.repeat(4), 16, (4, 4), (2, 2));
        assert_eq!(small, [50, 50, 50, 255].repeat(4));
    }
}
