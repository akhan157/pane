//! Decompresses host cursor bitmaps (`CursorShape.rgba_zstd`) to raw RGBA_8888
//! bytes so Kotlin can blit directly into an `android.graphics.Bitmap` without
//! shipping a Java/JNI zstd dependency.

use std::io::Read;

use anyhow::{Result, anyhow};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAX_CURSOR_BYTES: usize = 4 * 1024 * 1024; // 1024x1024 RGBA safety cap

pub fn decode_cursor_rgba(width: u16, height: u16, rgba_zstd: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("cursor dimensions overflow"))?;

    if expected == 0 {
        return Ok(Vec::new());
    }
    if expected > MAX_CURSOR_BYTES {
        return Err(anyhow!(
            "cursor bitmap too large: {width}x{height} ({expected} bytes)"
        ));
    }

    if rgba_zstd.len() >= 4 && rgba_zstd[..4] == ZSTD_MAGIC {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(rgba_zstd)
            .map_err(|e| anyhow!("zstd header decode failed: {e}"))?;
        let mut out = Vec::with_capacity(expected);
        let mut limited = (&mut decoder).take((expected + 1) as u64);
        limited.read_to_end(&mut out)?;
        if out.len() != expected {
            return Err(anyhow!(
                "cursor zstd decompressed {} bytes, expected {expected}",
                out.len()
            ));
        }
        return Ok(out);
    }

    // Fallback: host sent raw uncompressed RGBA_8888
    if rgba_zstd.len() == expected {
        return Ok(rgba_zstd.to_vec());
    }

    Err(anyhow!(
        "unexpected cursor bitmap payload size {} (expected {expected} raw or zstd)",
        rgba_zstd.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_rgba_passthrough() {
        let raw = vec![255u8; 16 * 16 * 4];
        let decoded = decode_cursor_rgba(16, 16, &raw).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn zstd_cursor_frame_decodes() {
        // Minimal valid zstd frame encoding 16 zero bytes (2x2 RGBA):
        // Magic: 28 b5 2f fd
        // FHD: 0x20 (single segment, no checksum, 1-byte FCS)
        // FCS: 0x10 (16 bytes)
        // Block header: last=1, type=1 (RLE), size=16 => (16 << 3) | (1 << 1) | 1 = 0x83, 0x00, 0x00
        // RLE byte: 0xAA
        let zstd_frame: [u8; 10] = [
            0x28, 0xB5, 0x2F, 0xFD, // magic
            0x20, // frame header descriptor
            0x10, // content size = 16
            0x83, 0x00, 0x00, // last RLE block of 16 bytes
            0xAA, // repeated byte
        ];
        let decoded = decode_cursor_rgba(2, 2, &zstd_frame).unwrap();
        assert_eq!(decoded, vec![0xAA; 16]);
    }

    #[test]
    fn rejects_mismatched_size() {
        assert!(decode_cursor_rgba(4, 4, &[1, 2, 3]).is_err());
    }

    #[test]
    fn damaged_pictures_are_refused_or_have_the_right_size() {
        let raw: Vec<u8> = (0..24 * 24 * 4).map(|i| (i / 7) as u8).collect();
        let packed = ruzstd::encoding::compress_to_vec(
            &raw[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let mut seed = 0xc0de_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        for _ in 0..20_000 {
            let mut bytes = packed.clone();
            for _ in 0..=next() % 3 {
                let at = next() % bytes.len();
                bytes[at] = next() as u8;
            }
            bytes.truncate(1 + next() % (2 * bytes.len()));
            if let Ok(picture) = decode_cursor_rgba(24, 24, &bytes) {
                assert_eq!(picture.len(), raw.len());
            }
        }
    }
}
