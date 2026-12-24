//! NVENC on Nvidia cards. The driver is loaded when needed, see `csrc/nvenc_encode.h`.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::Path;

use anyhow::{Result, bail};
use bytes::Bytes;
use pane_proto::VideoCodec;
use tracing::info;

use super::vaapi::{RawDmaBufInput, checked};
use crate::encoder::{EncodeRequest, EncodedPacket, EncoderConfig, VideoEncoder};
use crate::frame::{CapturedFrame, CapturedPixels};

enum Opaque {}

unsafe extern "C" {
    fn pane_nvenc_create(
        render_node: *const c_char,
        codec: c_int,
        width: u32,
        height: u32,
        base_qp: c_int,
        fps: u32,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut Opaque;
    fn pane_nvenc_destroy(enc: *mut Opaque);
    fn pane_nvenc_load_dmabuf(
        enc: *mut Opaque,
        input: *const RawDmaBufInput,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn pane_nvenc_load_cpu(
        enc: *mut Opaque,
        pixels: *const u8,
        stride: u32,
        width: u32,
        height: u32,
        rgba: bool,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn pane_nvenc_encode(
        enc: *mut Opaque,
        force_keyframe: bool,
        pts: i64,
        qp_delta: *mut i8,
        count: u32,
        data: *mut *const u8,
        size: *mut usize,
        is_keyframe: *mut bool,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn pane_nvenc_block(codec: c_int) -> u32;
    fn pane_nvenc_modifiers(
        render_node: *const c_char,
        out: *mut u64,
        max: c_int,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
}

/// QP the session is opened with; every block of every frame is given relative to it.
const BASE_QP: u8 = 28;

pub struct NvencEncoder {
    raw: *mut Opaque,
    config: EncoderConfig,
    block: u32,
    qp_delta: Vec<i8>,
}

// It has no thread affinity: each call takes its contexts along and leaves none behind.
unsafe impl Send for NvencEncoder {}

fn path(node: &Path) -> Result<CString> {
    Ok(CString::new(node.as_os_str().as_encoded_bytes())?)
}

/// Memory layouts screens can be handed over in without copying them.
pub fn modifiers(node: &Path) -> Result<Vec<u64>> {
    let node = path(node)?;
    let mut list = vec![0u64; 64];
    let mut err = [0 as c_char; 256];
    // SAFETY: the lengths passed are those of the buffers.
    let count = unsafe {
        pane_nvenc_modifiers(
            node.as_ptr(),
            list.as_mut_ptr(),
            list.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    let Ok(count) = usize::try_from(count) else {
        // SAFETY: always terminated.
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
        bail!("{msg}");
    };
    list.truncate(count);
    Ok(list)
}

impl NvencEncoder {
    pub fn open(render_node: &Path, config: EncoderConfig) -> Result<Self> {
        let node = path(render_node)?;
        // As in `vaapi_encode.h`.
        let codec = match config.decoder.codec {
            VideoCodec::Hevc => 0,
            VideoCodec::H264 => 1,
        };
        let mut raw = std::ptr::null_mut();
        checked("open NVENC encoder", |err, len| {
            raw = unsafe {
                pane_nvenc_create(
                    node.as_ptr(),
                    codec,
                    config.width,
                    config.height,
                    c_int::from(BASE_QP),
                    config.nominal_fps,
                    err,
                    len,
                )
            };
            c_int::from(raw.is_null())
        })?;
        info!(
            render_node = %render_node.display(),
            codec = ?config.decoder.codec,
            size = %format!("{}x{}", config.width, config.height),
            "Opened NVENC hardware encoder"
        );
        // SAFETY: only maps a number to a number.
        let block = unsafe { pane_nvenc_block(codec) };
        Ok(Self {
            raw,
            config,
            block,
            qp_delta: Vec::new(),
        })
    }
}

/// One QP offset per block: `damage` at one quality, the rest at another.
fn fill_map(map: &mut Vec<i8>, size: (u32, u32), block: u32, req: &EncodeRequest<'_>) {
    let (columns, rows) = (size.0.div_ceil(block), size.1.div_ceil(block));
    let offset = |qp: u8| qp as i8 - BASE_QP as i8;
    let whole = if req.damage.is_empty() {
        req.qp
    } else {
        req.background_qp
    };
    map.clear();
    map.resize((columns * rows) as usize, offset(whole));
    for r in req.damage {
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let span = |start: u16, length: u16, blocks: u32| {
            let end = (u32::from(start) + u32::from(length)).div_ceil(block);
            (u32::from(start) / block).min(blocks) as usize..end.min(blocks) as usize
        };
        for row in span(r.y, r.height, rows) {
            let line = &mut map[row * columns as usize..][..columns as usize];
            line[span(r.x, r.width, columns)].fill(offset(req.qp));
        }
    }
}

impl VideoEncoder for NvencEncoder {
    fn backend_name(&self) -> &'static str {
        match self.config.decoder.codec {
            VideoCodec::Hevc => "nvenc-hevc",
            VideoCodec::H264 => "nvenc-h264",
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn controls_regions(&self) -> bool {
        true
    }

    /// Always waits for the source; the copy is a fraction of a millisecond on the card.
    fn load(&mut self, frame: &CapturedFrame<'_>, _wait: bool) -> Result<()> {
        match frame.pixels {
            CapturedPixels::Gpu(image) => {
                let input = RawDmaBufInput::new(frame, &image);
                checked("import DMA-BUF", |err, len| unsafe {
                    pane_nvenc_load_dmabuf(self.raw, &input, err, len)
                })
            }
            CapturedPixels::Cpu { data, stride } => {
                let (width, height) = (frame.width, frame.height);
                // The last row may legitimately be shorter than a full stride.
                let needed =
                    stride as usize * (height as usize).saturating_sub(1) + width as usize * 4;
                if stride < width * 4 || !stride.is_multiple_of(4) || data.len() < needed {
                    bail!("CPU frame too small");
                }
                checked("upload CPU frame", |err, len| unsafe {
                    pane_nvenc_load_cpu(
                        self.raw,
                        data.as_ptr(),
                        stride,
                        width,
                        height,
                        !frame.format.is_bgra_order(),
                        err,
                        len,
                    )
                })
            }
            CapturedPixels::None => bail!("frame has no pixels"),
        }
    }

    fn encode(&mut self, req: &EncodeRequest<'_>) -> Result<EncodedPacket> {
        let size = self.dimensions();
        fill_map(&mut self.qp_delta, size, self.block, req);
        let (mut data, mut size, mut is_keyframe) = (std::ptr::null(), 0, false);
        checked("NVENC encode", |err, len| unsafe {
            pane_nvenc_encode(
                self.raw,
                req.force_keyframe,
                req.pts,
                self.qp_delta.as_mut_ptr(),
                self.qp_delta.len() as u32,
                &mut data,
                &mut size,
                &mut is_keyframe,
                err,
                len,
            )
        })?;
        let bitstream = if data.is_null() {
            Bytes::new()
        } else {
            // SAFETY: valid until the next call, and copied before that.
            Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(data, size) })
        };
        Ok(EncodedPacket {
            bitstream,
            is_keyframe,
        })
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        unsafe { pane_nvenc_destroy(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pane_proto::DamageRect;

    #[test]
    fn every_touched_block_gets_the_finer_quality() {
        let damage = [DamageRect {
            x: 31,
            y: 64,
            width: 2,
            height: 1,
        }];
        let mut req = EncodeRequest {
            force_keyframe: false,
            pts: 0,
            qp: 18,
            background_qp: 30,
            damage: &damage,
        };
        let mut map = Vec::new();
        fill_map(&mut map, (100, 70), 32, &req);
        assert_eq!(map, [2, 2, 2, 2, 2, 2, 2, 2, -10, -10, 2, 2]);

        // Beyond the edge, and without any region.
        let damage = [DamageRect {
            x: 90,
            y: 200,
            width: 500,
            height: 500,
        }];
        req.damage = &damage;
        fill_map(&mut map, (100, 70), 32, &req);
        assert_eq!(map, [2; 12]);
        req.damage = &[];
        fill_map(&mut map, (100, 70), 32, &req);
        assert_eq!(map, [-10; 12]);
    }
}
