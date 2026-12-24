use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use bytes::Bytes;
use pane_proto::VideoCodec;
use tracing::info;

use crate::encoder::{EncodeRequest, EncodedPacket, EncoderConfig, VideoEncoder};
use crate::frame::{CapturedFrame, CapturedPixels, PixelFormat};
use crate::linux::capture::GpuImage;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PaneVaapiRoi {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    qoffset: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct RawDmaBufInput {
    width: u32,
    height: u32,
    format: u32,
    drm_modifier: u64,
    num_planes: u32,
    fds: [c_int; 4],
    offsets: [u32; 4],
    pitches: [u32; 4],
    sizes: [u32; 4],
}

impl RawDmaBufInput {
    pub(super) fn new(frame: &CapturedFrame<'_>, image: &GpuImage<'_>) -> Self {
        let mut input = Self {
            width: frame.width,
            height: frame.height,
            format: match frame.format {
                PixelFormat::Unknown => PixelFormat::Bgrx,
                known => known,
            } as u32,
            drm_modifier: image.drm_modifier,
            num_planes: image.planes.len().min(4) as u32,
            fds: [-1; 4],
            offsets: [0; 4],
            pitches: [0; 4],
            sizes: [0; 4],
        };
        for (i, p) in image.planes.iter().take(4).enumerate() {
            input.fds[i] = p.fd;
            input.offsets[i] = p.offset;
            input.pitches[i] = p.stride;
            input.sizes[i] = p.size;
        }
        input
    }
}

#[repr(C)]
struct PaneVaapiPacket {
    data: *mut u8,
    size: usize,
    is_keyframe: bool,
    pts: i64,
}

#[repr(C)]
struct RawVaapiProbeInfo {
    driver_vendor: [c_char; 128],
    hevc_enc: bool,
    h264_enc: bool,
    vpp_supported: bool,
    hevc_max_roi_regions: u32,
    h264_max_roi_regions: u32,
}

enum PaneVaapiEncoderOpaque {}

const PANE_VAAPI_CODEC_HEVC: c_int = 0;
const PANE_VAAPI_CODEC_H264: c_int = 1;

unsafe extern "C" {
    fn pane_vaapi_probe(
        render_node: *const c_char,
        out_info: *mut RawVaapiProbeInfo,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;

    fn pane_vaapi_encoder_create(
        render_node: *const c_char,
        codec: c_int,
        width: u32,
        height: u32,
        base_qp: c_int,
        nominal_fps: u32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut PaneVaapiEncoderOpaque;

    fn pane_vaapi_encoder_destroy(enc: *mut PaneVaapiEncoderOpaque);

    fn pane_vaapi_encoder_load_dmabuf(
        enc: *mut PaneVaapiEncoderOpaque,
        input: *const RawDmaBufInput,
        wait: bool,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;

    fn pane_vaapi_encoder_load_cpu_bgra(
        enc: *mut PaneVaapiEncoderOpaque,
        bgra: *const u8,
        stride: u32,
        width: u32,
        height: u32,
        is_rgba_order: bool,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;

    fn pane_vaapi_encoder_encode_last(
        enc: *mut PaneVaapiEncoderOpaque,
        force_keyframe: bool,
        pts: i64,
        rois: *const PaneVaapiRoi,
        num_rois: u32,
        out_pkt: *mut PaneVaapiPacket,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;

    fn pane_vaapi_packet_free(pkt: *mut PaneVaapiPacket);

    #[cfg(test)]
    fn pane_vaapi_create_test_dmabuf(
        enc: *mut PaneVaapiEncoderOpaque,
        width: u32,
        height: u32,
        pattern_seed: u32,
        out_dmabuf: *mut RawDmaBufInput,
        out_surface_id: *mut u32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;

    #[cfg(test)]
    fn pane_vaapi_release_test_dmabuf(
        enc: *mut PaneVaapiEncoderOpaque,
        dmabuf: *mut RawDmaBufInput,
        surface_id: u32,
    );
}

/// QP the codec is opened with; every frame overrides it through region-of-interest offsets.
const BASE_QP: u8 = 28;

#[derive(Debug, Clone)]
pub struct VaapiProbeInfo {
    pub render_node: PathBuf,
    pub driver_vendor: String,
    pub hevc_enc: bool,
    pub h264_enc: bool,
    pub vpp_supported: bool,
    pub hevc_max_roi_regions: u32,
    pub h264_max_roi_regions: u32,
}

/// Probes VA-API encode + VPP + ROI capabilities on the specified DRM render node.
pub fn probe_vaapi_encoder(render_node: &Path) -> Result<VaapiProbeInfo> {
    let path_c = CString::new(render_node.to_string_lossy().as_bytes())?;
    let mut raw = RawVaapiProbeInfo {
        driver_vendor: [0; 128],
        hevc_enc: false,
        h264_enc: false,
        vpp_supported: false,
        hevc_max_roi_regions: 0,
        h264_max_roi_regions: 0,
    };
    let mut err_buf = [0 as c_char; 256];
    let rc = unsafe {
        pane_vaapi_probe(
            path_c.as_ptr(),
            &mut raw,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if rc != 0 {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_string_lossy();
        bail!("VA-API probe failed on {}: {msg}", render_node.display());
    }
    let vendor = unsafe { CStr::from_ptr(raw.driver_vendor.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    Ok(VaapiProbeInfo {
        render_node: render_node.to_path_buf(),
        driver_vendor: vendor,
        hevc_enc: raw.hevc_enc,
        h264_enc: raw.h264_enc,
        vpp_supported: raw.vpp_supported,
        hevc_max_roi_regions: raw.hevc_max_roi_regions,
        h264_max_roi_regions: raw.h264_max_roi_regions,
    })
}

#[derive(Debug, Clone)]
pub struct VulkanVideoCapabilities {
    pub device_name: String,
    pub encode_queue_family: Option<u32>,
    pub hevc_encode: bool,
    pub h264_encode: bool,
    pub quantization_map: bool,
    pub valve_rgb_conversion: bool,
    pub external_dmabuf: bool,
}

/// Probes Vulkan 1.4 physical devices for Vulkan Video hardware encode extensions.
pub fn probe_vulkan_video() -> Result<VulkanVideoCapabilities> {
    let entry = unsafe { ash::Entry::load().context("load libvulkan.so.1")? };
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"pane-host-video")
        .api_version(vk::make_api_version(0, 1, 3, 0));
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&create_info, None)? };

    let mut best: Option<VulkanVideoCapabilities> = None;
    let devices = unsafe { instance.enumerate_physical_devices()? };
    for pdev in devices {
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
        let has_ext = |target: &str| {
            exts.iter().any(|e| {
                unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }.to_string_lossy() == target
            })
        };

        let has_queue = has_ext("VK_KHR_video_encode_queue");
        let encode_queue_family = if has_queue {
            let qf = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            qf.iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR))
                .map(|i| i as u32)
        } else {
            None
        };

        let caps = VulkanVideoCapabilities {
            device_name,
            encode_queue_family,
            hevc_encode: has_ext("VK_KHR_video_encode_h265"),
            h264_encode: has_ext("VK_KHR_video_encode_h264"),
            quantization_map: has_ext("VK_KHR_video_encode_quantization_map"),
            valve_rgb_conversion: has_ext("VK_VALVE_video_encode_rgb_conversion"),
            external_dmabuf: has_ext("VK_EXT_external_memory_dma_buf"),
        };

        let is_better = best.as_ref().is_none_or(|prev| {
            (caps.hevc_encode as u8 + caps.quantization_map as u8 + caps.valve_rgb_conversion as u8)
                > (prev.hevc_encode as u8
                    + prev.quantization_map as u8
                    + prev.valve_rgb_conversion as u8)
        });
        if is_better {
            best = Some(caps);
        }
    }

    unsafe { instance.destroy_instance(None) };
    best.ok_or_else(|| anyhow!("no Vulkan physical device found"))
}

/// Zero-copy DMA-BUF -> VA-API colour conversion -> `hevc_vaapi`/`h264_vaapi`.
pub struct VaapiEncoder {
    raw: *mut PaneVaapiEncoderOpaque,
    config: EncoderConfig,
}

// The encoder has no thread affinity; exclusive access is enforced by `&mut self`.
unsafe impl Send for VaapiEncoder {}

/// Calls an FFI function with an error buffer and converts failure into an error.
pub(super) fn checked(what: &str, call: impl FnOnce(*mut c_char, usize) -> c_int) -> Result<()> {
    let mut err = [0 as c_char; 256];
    if call(err.as_mut_ptr(), err.len()) == 0 {
        return Ok(());
    }
    let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
    bail!("{what}: {msg}")
}

impl VaapiEncoder {
    pub fn open(render_node: &Path, config: EncoderConfig) -> Result<Self> {
        let node = CString::new(render_node.to_string_lossy().as_bytes())?;
        let codec = match config.decoder.codec {
            VideoCodec::Hevc => PANE_VAAPI_CODEC_HEVC,
            VideoCodec::H264 => PANE_VAAPI_CODEC_H264,
        };
        let mut raw = std::ptr::null_mut();
        checked("open VA-API encoder", |err, len| {
            raw = unsafe {
                pane_vaapi_encoder_create(
                    node.as_ptr(),
                    codec,
                    config.width,
                    config.height,
                    BASE_QP as c_int,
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
            "Opened VA-API hardware encoder"
        );
        Ok(Self { raw, config })
    }

    fn load_dmabuf(&mut self, input: &RawDmaBufInput, wait: bool) -> Result<()> {
        checked("import DMA-BUF", |err, len| unsafe {
            pane_vaapi_encoder_load_dmabuf(self.raw, input, wait, err, len)
        })
    }

    pub fn load_cpu_bgra(&mut self, bgra: &[u8], stride: u32, is_rgba_order: bool) -> Result<()> {
        let (width, height) = (self.config.width, self.config.height);
        // The last row may legitimately be shorter than a full stride.
        let needed = stride as usize * (height as usize - 1) + width as usize * 4;
        if stride < width * 4 || bgra.len() < needed {
            bail!(
                "CPU frame too small ({} < {needed} bytes, stride {stride})",
                bgra.len()
            );
        }
        checked("upload CPU frame", |err, len| unsafe {
            pane_vaapi_encoder_load_cpu_bgra(
                self.raw,
                bgra.as_ptr(),
                stride,
                width,
                height,
                is_rgba_order,
                err,
                len,
            )
        })
    }
}

/// Averages the pixels each new one covers. Only for frames that are not on the GPU anyway.
fn shrink(data: &[u8], stride: u32, from: (u32, u32), to: (u32, u32)) -> Result<Vec<u8>> {
    let (stride, w, h) = (stride as usize, from.0 as usize, from.1 as usize);
    let (tw, th) = (to.0 as usize, to.1 as usize);
    if data.len() < stride * (h - 1) + w * 4 {
        bail!("CPU frame too small");
    }
    let mut out = Vec::with_capacity(tw * th * 4);
    for y in 0..th {
        let rows = y * h / th..((y + 1) * h).div_ceil(th).min(h);
        for x in 0..tw {
            let columns = x * w / tw..((x + 1) * w).div_ceil(tw).min(w);
            let mut sum = [0u32; 4];
            for row in rows.clone() {
                let line = &data[row * stride..];
                for column in columns.clone() {
                    for (s, v) in sum.iter_mut().zip(&line[column * 4..column * 4 + 4]) {
                        *s += u32::from(*v);
                    }
                }
            }
            let count = (rows.len() * columns.len()) as u32;
            out.extend(sum.map(|s| (s / count) as u8));
        }
    }
    Ok(out)
}

fn qp_offset(qp: u8) -> f32 {
    (qp as f32 - BASE_QP as f32) / 51.0
}

/// Where regions overlap, VA-API applies the first one listed.
fn build_rois(width: u32, height: u32, req: &EncodeRequest<'_>) -> Vec<PaneVaapiRoi> {
    const MAX_REGIONS: usize = 16;
    // The driver rounds the position down to whole blocks but the size up separately, which cuts
    // off the far edge of a region that does not start on a block. 64 is the largest block in use.
    const BLOCK: i32 = 64;
    let (w, h) = (width as i32, height as i32);
    let mut rois = Vec::new();
    let whole = |qp| PaneVaapiRoi {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
        qoffset: qp_offset(qp),
    };
    if req.damage.is_empty() || req.damage.len() > MAX_REGIONS {
        rois.push(whole(req.qp));
        return rois;
    }
    for r in req.damage {
        let left = (r.x as i32).clamp(0, w) / BLOCK * BLOCK;
        let top = (r.y as i32).clamp(0, h) / BLOCK * BLOCK;
        let up = |v: i32| (v + BLOCK - 1) / BLOCK * BLOCK;
        let right = up(r.x as i32 + r.width as i32).min(w);
        let bottom = up(r.y as i32 + r.height as i32).min(h);
        if right > left && bottom > top {
            rois.push(PaneVaapiRoi {
                left,
                top,
                right,
                bottom,
                qoffset: qp_offset(req.qp),
            });
        }
    }
    rois.push(whole(req.background_qp));
    rois
}

impl VideoEncoder for VaapiEncoder {
    fn backend_name(&self) -> &'static str {
        match self.config.decoder.codec {
            VideoCodec::Hevc => "vaapi-hevc",
            VideoCodec::H264 => "vaapi-h264",
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn controls_regions(&self) -> bool {
        true
    }

    fn load(&mut self, frame: &CapturedFrame<'_>, wait: bool) -> Result<()> {
        match frame.pixels {
            CapturedPixels::Gpu(image) => {
                let input = RawDmaBufInput::new(frame, &image);
                self.load_dmabuf(&input, wait)
            }
            CapturedPixels::Cpu { data, stride } => {
                let rgba = !frame.format.is_bgra_order();
                let (from, to) = ((frame.width, frame.height), self.dimensions());
                if to.0 < from.0 || to.1 < from.1 {
                    self.load_cpu_bgra(&shrink(data, stride, from, to)?, to.0 * 4, rgba)
                } else {
                    self.load_cpu_bgra(data, stride, rgba)
                }
            }
            CapturedPixels::None => bail!("frame has no pixels"),
        }
    }

    fn encode(&mut self, req: &EncodeRequest<'_>) -> Result<EncodedPacket> {
        let rois = build_rois(self.config.width, self.config.height, req);
        let mut pkt = PaneVaapiPacket {
            data: std::ptr::null_mut(),
            size: 0,
            is_keyframe: false,
            pts: 0,
        };
        checked("VA-API encode", |err, len| unsafe {
            pane_vaapi_encoder_encode_last(
                self.raw,
                req.force_keyframe,
                req.pts,
                rois.as_ptr(),
                rois.len() as u32,
                &mut pkt,
                err,
                len,
            )
        })?;
        let bitstream = if pkt.data.is_null() {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(pkt.data, pkt.size) })
        };
        unsafe { pane_vaapi_packet_free(&mut pkt) };
        Ok(EncodedPacket {
            bitstream,
            is_keyframe: pkt.is_keyframe,
        })
    }
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        unsafe { pane_vaapi_encoder_destroy(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::parse_hevc_sps_max_num_reorder_pics;
    use crate::linux::gpu::default_render_node;
    use pane_proto::DamageRect;

    fn text_pattern(width: u32, height: u32, seed: u32) -> Vec<u8> {
        let mut buf = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let ink = ((x + seed * 11) * 7 + y * 3) % 14 < 4 && (y + x / 40) % 18 < 12;
                let v = if ink { 242 } else { 24 };
                buf.extend_from_slice(&[v, v, v, 255]);
            }
        }
        buf
    }

    fn open_on(node: PathBuf, codec: VideoCodec, width: u32, height: u32) -> VaapiEncoder {
        VaapiEncoder::open(
            &node,
            EncoderConfig {
                decoder: codec.into(),
                width,
                height,
                nominal_fps: 60,
            },
        )
        .expect("open encoder")
    }

    fn open(codec: VideoCodec, width: u32, height: u32) -> Option<VaapiEncoder> {
        let node = default_render_node();
        node.exists().then(|| open_on(node, codec, width, height))
    }

    /// Every GPU of this PC that can encode: drivers differ in what they make of the same request.
    fn encoding_nodes() -> Vec<PathBuf> {
        (128..136)
            .map(|n| PathBuf::from(format!("/dev/dri/renderD{n}")))
            .filter(|node| probe_vaapi_encoder(node).is_ok_and(|p| p.hevc_enc && p.h264_enc))
            .collect()
    }

    fn req(force_keyframe: bool, pts: i64, qp: u8) -> EncodeRequest<'static> {
        EncodeRequest {
            force_keyframe,
            pts,
            qp,
            background_qp: qp,
            damage: &[],
        }
    }

    #[test]
    fn shrinking_averages() {
        // 4x2 with a wider stride: left half white, right half black.
        let mut data = Vec::new();
        for _ in 0..2 {
            data.extend([255; 8]);
            data.extend([0; 12]);
        }
        let small = shrink(&data, 20, (4, 2), (2, 1)).unwrap();
        assert_eq!(small, [255, 255, 255, 255, 0, 0, 0, 0]);
        assert!(shrink(&data[..30], 20, (4, 2), (2, 1)).is_err());
    }

    #[test]
    fn rois_put_damage_before_background_and_clip() {
        let damage = [DamageRect {
            x: 600,
            y: 10,
            width: 100,
            height: 20,
        }];
        let rois = build_rois(
            640,
            360,
            &EncodeRequest {
                force_keyframe: false,
                pts: 0,
                qp: 20,
                background_qp: 40,
                damage: &damage,
            },
        );
        assert_eq!(rois.len(), 2);
        assert_eq!((rois[0].left, rois[0].right), (576, 640));
        assert!(rois[0].qoffset < 0.0 && rois[1].qoffset > 0.0);
        assert_eq!((rois[1].right, rois[1].bottom), (640, 360));
    }

    #[test]
    fn live_probe() {
        let node = &default_render_node();
        if !node.exists() {
            return;
        }
        let va = probe_vaapi_encoder(node).expect("probe_vaapi_encoder");
        assert!(va.hevc_enc && va.h264_enc && va.vpp_supported);
        assert!(va.hevc_max_roi_regions > 0 && va.h264_max_roi_regions > 0);
        probe_vulkan_video().expect("probe_vulkan_video");
    }

    /// The whole quality scheme rests on ROI offsets really changing the QP on this hardware.
    #[test]
    fn live_per_frame_qp_controls_size_without_reopening() {
        for codec in [VideoCodec::Hevc, VideoCodec::H264] {
            let Some(mut enc) = open(codec, 1280, 720) else {
                return;
            };
            enc.load_cpu_bgra(&text_pattern(1280, 720, 1), 1280 * 4, false)
                .unwrap();
            let mut sizes = Vec::new();
            for (i, qp) in [18u8, 28, 38].into_iter().enumerate() {
                let pkt = enc.encode(&req(true, i as i64, qp)).unwrap();
                assert!(pkt.is_keyframe);
                sizes.push(pkt.bitstream.len());
            }
            println!("{codec:?} keyframe bytes at QP 18/28/38: {sizes:?}");
            assert!(
                sizes[0] as f64 > sizes[1] as f64 * 1.2,
                "{codec:?} {sizes:?}"
            );
            assert!(
                sizes[1] as f64 > sizes[2] as f64 * 1.2,
                "{codec:?} {sizes:?}"
            );
        }
    }

    #[test]
    fn live_dmabuf_load_then_repeat_encode() {
        let Some(mut enc) = open(VideoCodec::Hevc, 640, 360) else {
            return;
        };
        assert!(enc.encode(&req(true, 0, 26)).is_err(), "nothing loaded yet");

        let mut dmabuf = RawDmaBufInput {
            width: 0,
            height: 0,
            format: 0,
            drm_modifier: 0,
            num_planes: 0,
            fds: [-1; 4],
            offsets: [0; 4],
            pitches: [0; 4],
            sizes: [0; 4],
        };
        let mut surface = 0u32;
        checked("test DMA-BUF", |err, len| unsafe {
            pane_vaapi_create_test_dmabuf(enc.raw, 640, 360, 1, &mut dmabuf, &mut surface, err, len)
        })
        .unwrap();
        enc.load_dmabuf(&dmabuf, true).unwrap();
        // The source is gone; everything below must work from the encoder's own copy.
        unsafe { pane_vaapi_release_test_dmabuf(enc.raw, &mut dmabuf, surface) };

        let key = enc.encode(&req(true, 1, 38)).unwrap();
        assert!(key.is_keyframe);
        assert_eq!(
            parse_hevc_sps_max_num_reorder_pics(&key.bitstream).unwrap(),
            0
        );
        let sharp = enc.encode(&req(false, 2, 18)).unwrap();
        assert!(!sharp.is_keyframe && !sharp.bitstream.is_empty());
        let settled = enc.encode(&req(false, 3, 18)).unwrap();
        assert!(
            settled.bitstream.len() < sharp.bitstream.len() / 2,
            "nothing left to refine"
        );
        assert!(enc.encode(&req(true, 4, 26)).unwrap().is_keyframe);
    }

    #[test]
    fn live_phone_and_desktop_sizes_have_no_reordering() {
        for (w, h) in [(1080u32, 2400u32), (1968, 2184), (1920, 1080)] {
            let Some(mut enc) = open(VideoCodec::Hevc, w, h) else {
                return;
            };
            enc.load_cpu_bgra(&text_pattern(w, h, 3), w * 4, false)
                .unwrap();
            let key = enc.encode(&req(true, 0, 26)).unwrap();
            assert_eq!(
                parse_hevc_sps_max_num_reorder_pics(&key.bitstream).unwrap(),
                0
            );
        }
    }

    /// Small edits must arrive intact wherever they are, not only where they fill whole blocks.
    #[test]
    fn live_small_changes_are_sharp_up_to_their_edges() {
        for node in encoding_nodes() {
            small_changes_are_sharp_on(&node);
        }
    }

    fn small_changes_are_sharp_on(node: &Path) {
        use std::io::Write;
        const W: usize = 640;
        const H: usize = 360;
        for (codec, format) in [(VideoCodec::Hevc, "hevc"), (VideoCodec::H264, "h264")] {
            let mut enc = open_on(node.to_path_buf(), codec, W as u32, H as u32);
            let mut picture = text_pattern(W as u32, H as u32, 1);
            let mut expected = Vec::new();
            let mut stream = Vec::new();
            for i in 0..24usize {
                let damage = [DamageRect {
                    x: (i * 53 % 460) as u16,
                    y: (i * 37 % 310) as u16,
                    width: 150,
                    height: 40,
                }];
                if i > 0 {
                    let new = text_pattern(W as u32, H as u32, i as u32 + 1);
                    let r = &damage[0];
                    for y in r.y as usize..(r.y + r.height) as usize {
                        let row =
                            (y * W + r.x as usize) * 4..(y * W + (r.x + r.width) as usize) * 4;
                        picture[row.clone()].copy_from_slice(&new[row]);
                    }
                }
                enc.load_cpu_bgra(&picture, W as u32 * 4, false).unwrap();
                let packet = enc
                    .encode(&EncodeRequest {
                        force_keyframe: i == 0,
                        pts: i as i64,
                        qp: 18,
                        background_qp: if i == 0 { 18 } else { 30 },
                        damage: if i == 0 { &[] } else { &damage },
                    })
                    .unwrap();
                stream.extend_from_slice(&packet.bitstream);
                expected.push(picture.clone());
            }
            let Ok(mut ffmpeg) = std::process::Command::new("ffmpeg")
                .args([
                    "-v", "error", "-f", format, "-i", "-", "-f", "rawvideo", "-pix_fmt", "bgra",
                    "-",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
            else {
                return;
            };
            let mut stdin = ffmpeg.stdin.take().unwrap();
            let writer = std::thread::spawn(move || stdin.write_all(&stream));
            let decoded = ffmpeg.wait_with_output().unwrap().stdout;
            writer.join().unwrap().unwrap();
            assert_eq!(decoded.len(), 24 * W * H * 4);
            let mut worst = 0;
            for (i, (got, want)) in decoded.chunks(W * H * 4).zip(&expected).enumerate() {
                // Green, by blocks, so that a small broken area is not averaged away.
                for by in 0..H / 8 {
                    for bx in 0..W / 8 {
                        let error: u32 = (0..64)
                            .map(|n| ((by * 8 + n / 8) * W + bx * 8 + n % 8) * 4 + 1)
                            .map(|at| (got[at] as i32 - want[at] as i32).unsigned_abs())
                            .sum();
                        if error / 64 > worst {
                            worst = error / 64;
                            println!("{codec:?} frame {i} at {},{}: {worst}", bx * 8, by * 8);
                        }
                    }
                }
            }
            assert!(worst < 8, "{codec:?} on {}: {worst}", node.display());
        }
    }

    #[test]
    fn cpu_upload_rejects_short_buffers() {
        let Some(mut enc) = open(VideoCodec::Hevc, 640, 360) else {
            return;
        };
        assert!(enc.load_cpu_bgra(&[0; 100], 640 * 4, false).is_err());
        assert!(
            enc.load_cpu_bgra(&vec![0; 640 * 360 * 4], 100, false)
                .is_err()
        );
    }
}
