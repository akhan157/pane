//! What is asked of the driver: a monitor of one size, and the description by which Windows knows it.

use std::fmt;
use std::str::FromStr;

/// The maker in the monitor's description. Windows calls the monitor `PAN0001`.
const MAKER: [u8; 3] = *b"PAN";
pub const MONITOR: &str = "PAN0001";

pub type Size = (u32, u32);

/// 12 bits, and even for the encoder.
pub const LARGEST: u32 = 4094;

/// A monitor for a phone. It has a mode for every size the phone is known to have, so that turning or
/// folding the phone only changes the mode. A monitor that goes away takes its windows along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    hz: u32,
    scale_percent: u32,
    sizes: Vec<Size>,
}

/// Sizes to remember, not counting that each can be turned.
const KNOWN: usize = 4;

fn turned((width, height): Size) -> Size {
    (height, width)
}

impl Request {
    /// `known` are sizes of earlier, the latest first.
    pub fn new(size: Size, known: &[Size], hz: u32, scale_percent: u32) -> Option<Self> {
        let mut upright: Vec<Size> = Vec::new();
        for &(w, h) in [size].iter().chain(known) {
            let one = (w.min(h), w.max(h));
            if !upright.contains(&one) && upright.len() < KNOWN {
                upright.push(one);
            }
        }
        let mut sizes = Vec::new();
        for one in upright {
            sizes.push(one);
            if turned(one) != one {
                sizes.push(turned(one));
            }
        }
        let request = Self {
            hz,
            scale_percent,
            sizes,
        };
        request.is_fine().then_some(request)
    }

    fn is_fine(&self) -> bool {
        let side = 320..=LARGEST;
        (24..=240).contains(&self.hz)
            && (50..=400).contains(&self.scale_percent)
            && (1..=KNOWN * 2).contains(&self.sizes.len())
            && self
                .sizes
                .iter()
                .all(|(w, h)| side.contains(w) && side.contains(h))
    }

    /// Whether the monitor for this one also does for `other`.
    pub fn covers(&self, other: &Self) -> bool {
        (self.hz, self.scale_percent) == (other.hz, other.scale_percent)
            && other.sizes.iter().all(|size| self.sizes.contains(size))
    }

    pub fn sizes(&self) -> &[Size] {
        &self.sizes
    }

    fn largest(&self) -> Size {
        let area = |&(w, h): &Size| (w * h, h);
        self.sizes
            .iter()
            .copied()
            .max_by_key(area)
            .unwrap_or((320, 320))
    }

    /// By this, Windows and Pane know the monitor again: a phone and how large things are on it.
    pub fn serial(&self) -> u32 {
        let (width, height) = self.largest();
        [width, height, self.scale_percent]
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .fold(0x811c_9dc5, |hash, byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            })
    }

    /// The driver's settings file.
    pub fn settings(&self) -> String {
        let hz = self.hz;
        let modes: String = self
            .sizes
            .iter()
            .map(|(width, height)| {
                format!(
                    "    <resolution><width>{width}</width><height>{height}</height>\
                     <refresh_rate>{hz}</refresh_rate></resolution>\n"
                )
            })
            .collect();
        format!(
            "<?xml version='1.0' encoding='utf-8'?>
<vdd_settings>
  <monitors><count>1</count></monitors>
  <gpu><friendlyname>default</friendlyname></gpu>
  <resolutions>
{modes}  </resolutions>
  <edid><CustomEdid>true</CustomEdid><PreventSpoof>true</PreventSpoof></edid>
  <cursor>
    <HardwareCursor>true</HardwareCursor><AlphaCursorSupport>true</AlphaCursorSupport>
    <CursorMaxX>128</CursorMaxX><CursorMaxY>128</CursorMaxY>
  </cursor>
</vdd_settings>
"
        )
    }

    /// The monitor's description (EDID 1.4).
    ///
    /// Windows chooses the text size by how dense the pixels are, so the monitor claims to be as large
    /// as the wanted text size makes it.
    pub fn edid(&self) -> [u8; 128] {
        let (hz, scale_percent) = (self.hz, self.scale_percent);
        let (width, height) = self.largest();
        let mm = |pixels: u32| (pixels * 2540 / (96 * scale_percent)).min(2550);
        let (wide, high) = (mm(width), mm(height));
        let mut e = [0u8; 128];
        e[1..7].fill(0xff);
        let maker = MAKER.iter().fold(0, |id, c| id << 5 | u16::from(c - b'@'));
        e[8..10].copy_from_slice(&maker.to_be_bytes());
        e[10] = 1; // product
        e[12..16].copy_from_slice(&self.serial().to_le_bytes());
        e[16..18].copy_from_slice(&[1, 36]); // week and year of making
        e[18..20].copy_from_slice(&[1, 4]); // version
        e[20] = 0xa5; // digital, 8 bits per color
        e[21..23].copy_from_slice(&[(wide / 10) as u8, (high / 10) as u8]);
        e[23..25].copy_from_slice(&[0x78, 0x06]); // gamma 2.2, sRGB, first mode is the native one
        e[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
        e[38..54].fill(1); // no standard modes

        const BLANK: (u32, u32) = (160, 40);
        let pixels = u64::from(width + BLANK.0) * u64::from(height + BLANK.1);
        let clock = (pixels * u64::from(hz) / 10_000).min(u64::from(u16::MAX)) as u16;
        let high_bits = |a: u32, b: u32| ((a >> 8) << 4 | b >> 8) as u8;
        let mode = &mut e[54..72];
        mode[0..2].copy_from_slice(&clock.to_le_bytes());
        mode[2..5].copy_from_slice(&[width as u8, BLANK.0 as u8, high_bits(width, BLANK.0)]);
        mode[5..8].copy_from_slice(&[height as u8, BLANK.1 as u8, high_bits(height, BLANK.1)]);
        mode[8..11].copy_from_slice(&[48, 32, 0x36]); // where the sync pulses are
        mode[12..15].copy_from_slice(&[wide as u8, high as u8, high_bits(wide, high)]);
        mode[17] = 0x1e;
        e[72..90].copy_from_slice(b"\0\0\0\xfc\0Pane\n        ");
        e[93] = 0x10; // unused
        e[111] = 0x10;
        e[127] = e.iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
        e
    }
}

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.hz, self.scale_percent)?;
        self.sizes
            .iter()
            .try_for_each(|(width, height)| write!(f, " {width} {height}"))
    }
}

impl FromStr for Request {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let numbers: Vec<u32> = s
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| ())?;
        let [hz, scale_percent, sizes @ ..] = &numbers[..] else {
            return Err(());
        };
        let (sizes, rest) = sizes.as_chunks::<2>();
        let request = Self {
            hz: *hz,
            scale_percent: *scale_percent,
            sizes: sizes.iter().map(|&[w, h]| (w, h)).collect(),
        };
        (rest.is_empty() && request.is_fine())
            .then_some(request)
            .ok_or(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INNER: Size = (1968, 2184);
    const COVER: Size = (1080, 2520);

    #[test]
    fn requests_survive_the_pipe() {
        let request = Request::new(INNER, &[COVER], 120, 200).unwrap();
        assert_eq!(request.to_string().parse(), Ok(request));
    }

    #[test]
    fn nonsense_is_refused() {
        for bad in [
            "",
            "120 200",
            "120 200 2076",
            "120 200 2076 2152 1",
            "120 200 0 2152",
            "120 200 2076 99999",
            "0 200 2076 2152",
            "120 0 2076 2152",
            "120 200 2076 <x>",
            "120 200 -1 2152",
            &format!("120 200{}", " 2076 2152".repeat(9)),
        ] {
            assert_eq!(bad.parse::<Request>(), Err(()), "{bad}");
        }
        assert_eq!(Request::new((0, 5), &[], 60, 100), None);
    }

    #[test]
    fn turning_and_folding_need_no_other_monitor() {
        let known = Request::new(INNER, &[COVER], 120, 175).unwrap();
        for size in [INNER, turned(INNER), COVER, turned(COVER)] {
            let next = Request::new(size, &[INNER, COVER], 120, 175).unwrap();
            assert!(known.covers(&next));
            assert_eq!(known.serial(), next.serial());
        }
        assert!(!known.covers(&Request::new((1200, 1600), &[], 120, 175).unwrap()));
        let larger_text = Request::new(INNER, &[COVER], 120, 200).unwrap();
        assert!(!known.covers(&larger_text));
        assert_ne!(known.serial(), larger_text.serial());
    }

    #[test]
    fn old_sizes_are_forgotten() {
        let known: Vec<Size> = (0..9).map(|n| (1000 + n, 2000)).collect();
        let request = Request::new(INNER, &known, 60, 100).unwrap();
        assert_eq!(request.sizes().len(), KNOWN * 2);
        assert_eq!(request.sizes()[0], INNER);
    }

    #[test]
    fn description_is_valid() {
        for (size, hz, scale) in [
            ((2076, 2152), 120, 200),
            ((LARGEST, LARGEST), 240, 50),
            ((320, 320), 24, 400),
        ] {
            let e = Request::new(size, &[], hz, scale).unwrap().edid();
            assert_eq!(e.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
            assert_eq!(e[..8], [0, 255, 255, 255, 255, 255, 255, 0]);
            let side = |low: usize, high: usize| u32::from(e[low]) | u32::from(e[high] >> 4) << 8;
            assert_eq!((side(56, 58), side(59, 61)), size);
        }
    }

    #[test]
    fn pixels_are_as_dense_as_the_text_is_large() {
        let e = Request::new((2076, 2152), &[], 120, 200).unwrap().edid();
        let mm = u32::from(e[66]) | u32::from(e[68] >> 4) << 8;
        assert_eq!((2076.0 * 25.4 / f64::from(mm)).round(), 192.0);
    }
}
