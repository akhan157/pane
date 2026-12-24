//! Microsoft's encoder leaves out what its colors mean. Phones then guess, and show dark colors too
//! bright. So it is added to the stream's header here.

use anyhow::{Result, bail};
use bytes::Bytes;

use crate::encoder::remove_emulation_prevention;

struct Bits<'a> {
    from: &'a [u8],
    at: usize,
    out: Vec<bool>,
}

impl Bits<'_> {
    /// Reads without copying.
    fn skip(&mut self, count: u32) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            let Some(byte) = self.from.get(self.at / 8) else {
                bail!("the header ends early");
            };
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Ok(value)
    }

    fn put(&mut self, value: u32, count: u32) {
        self.out
            .extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
    }

    fn copy(&mut self, count: u32) -> Result<u32> {
        let value = self.skip(count)?;
        self.put(value, count);
        Ok(value)
    }

    /// Numbers of variable length.
    fn copy_number(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.copy(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                bail!("not a number");
            }
        }
        Ok((1 << zeros) - 1 + self.copy(zeros)?)
    }
}

/// `nal` is a sequence parameter set without its start code.
fn describe_header(nal: &[u8]) -> Result<Vec<u8>> {
    let plain = remove_emulation_prevention(nal);
    let mut bits = Bits {
        from: &plain,
        at: 0,
        out: Vec::new(),
    };
    bits.copy(8)?;
    let profile = bits.copy(8)?;
    bits.copy(16)?;
    bits.copy_number()?;
    if profile >= 100 {
        if bits.copy_number()? == 3 {
            bits.copy(1)?;
        }
        bits.copy_number()?;
        bits.copy_number()?;
        bits.copy(1)?;
        if bits.copy(1)? == 1 {
            bail!("has scaling lists");
        }
    }
    bits.copy_number()?;
    match bits.copy_number()? {
        0 => {
            bits.copy_number()?;
        }
        1 => bail!("has an order of its own"),
        _ => {}
    }
    bits.copy_number()?;
    bits.copy(1)?;
    bits.copy_number()?;
    bits.copy_number()?;
    if bits.copy(1)? == 0 {
        bits.copy(1)?;
    }
    bits.copy(1)?;
    if bits.copy(1)? == 1 {
        for _ in 0..4 {
            bits.copy_number()?;
        }
    }

    let described = bits.skip(1)? == 1;
    bits.put(1, 1);
    // Shape of a pixel, then overscan.
    if !described {
        bits.put(0, 2);
    } else {
        if bits.copy(1)? == 1 && bits.copy(8)? == 255 {
            bits.copy(32)?;
        }
        if bits.copy(1)? == 1 {
            bits.copy(1)?;
        }
        if bits.skip(1)? == 1 {
            bits.skip(4)?;
            if bits.skip(1)? == 1 {
                bits.skip(24)?;
            }
        }
    }
    // Any kind of video, 16 to 235, primaries of BT.709, curve of sRGB, matrix of BT.709.
    bits.put(1, 1);
    bits.put(5, 3);
    bits.put(0, 1);
    bits.put(1, 1);
    bits.put(1, 8);
    bits.put(13, 8);
    bits.put(1, 8);
    if described {
        // The rest, with the 1 that marks the end.
        while bits.copy(1).is_ok() {}
        let end = bits.out.iter().rposition(|bit| *bit).unwrap_or(0);
        bits.out.truncate(end + 1);
    } else {
        // Nothing about sampling, times, buffers and limits.
        bits.put(0, 6);
        bits.put(1, 1);
    }

    let mut nal = Vec::with_capacity(bits.out.len() / 8 + 4);
    for byte in bits.out.chunks(8) {
        let byte = (0..8).fold(0, |all, bit| {
            all << 1 | u8::from(byte.get(bit) == Some(&true))
        });
        if byte <= 3 && nal.ends_with(&[0, 0]) {
            nal.push(3);
        }
        nal.push(byte);
    }
    Ok(nal)
}

/// Completes the header in an encoded keyframe.
pub fn describe(stream: &[u8]) -> Result<Bytes> {
    let next = |from: usize| {
        let found = stream[from..].windows(3).position(|w| w == [0, 0, 1]);
        found.map(|at| from + at)
    };
    let mut start = next(0);
    while let Some(at) = start {
        let nal = at + 3;
        start = next(nal);
        if stream.get(nal).is_some_and(|kind| kind & 31 == 7) {
            let end = start.unwrap_or(stream.len());
            // Zeros before the next start code are not part of it.
            let zeros = stream[nal..end].iter().rev().take_while(|b| **b == 0);
            let end = end - zeros.count();
            let header = describe_header(&stream[nal..end])?;
            return Ok([&stream[..nal], &header, &stream[end..]].concat().into());
        }
    }
    bail!("a keyframe without a header")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        let digits = hex.as_bytes().chunks(2);
        digits
            .map(|two| u8::from_str_radix(str::from_utf8(two).unwrap(), 16).unwrap())
            .collect()
    }

    /// From x264: old television colors, times and buffer sizes, and one without colors. Then
    /// Microsoft's.
    const HEADERS: [&str; 3] = [
        "67640028acb6028032d80b50505054000003000400000301e1920003d090007a12934c01e3065c",
        "67640028acd94050065b0110000003001000000780f1831960",
        "67640028ac2b4028032d8088000003000800000303c06d044235",
    ];

    #[test]
    fn complete_headers_stay_as_they_are() {
        for header in HEADERS {
            let once = describe_header(&bytes(header)).unwrap();
            assert_ne!(once, bytes(header));
            assert_eq!(describe_header(&once).unwrap(), once);
            assert!(!once.windows(3).any(|w| w[..2] == [0, 0] && w[2] < 3));
            // Colors are the only thing that is added.
            assert!(once.len() <= header.len() / 2 + 4);
        }
    }

    /// What ffprobe reads as BT.709, sRGB and 16 to 235.
    #[test]
    fn the_header_of_windows_gets_its_colors() {
        let described = describe_header(&bytes(HEADERS[2])).unwrap();
        let expected = "67640028ac2b4028032d80b5010d0140000003004000001e03682211a8";
        assert_eq!(described, bytes(expected));
    }

    #[test]
    fn only_the_header_changes() {
        let header = bytes(HEADERS[0]);
        let stream = [
            &[0, 0, 0, 1],
            &header[..],
            &[0, 0, 0, 1, 0x65, 7, 0, 0, 1, 1],
        ]
        .concat();
        let described = describe(&stream).unwrap();
        assert!(described.starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(described.ends_with(&[0, 0, 0, 1, 0x65, 7, 0, 0, 1, 1]));
        assert!(describe(&[0, 0, 1, 0x65, 7]).is_err());
        for end in 0..header.len() {
            let _ = describe_header(&header[..end]);
        }
    }
}
