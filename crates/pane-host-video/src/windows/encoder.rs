//! Microsoft's own encoders, which run on the processor. They work on every PC, so they are what is
//! left where no graphics card can do it.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use pane_proto::{DamageRect, VideoCodec};
use tracing::{info, warn};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::convert::{Nv12, Turn, shrink_area};
use crate::describe::describe;
use crate::encoder::{EncodeRequest, EncodedPacket, EncoderConfig, VideoEncoder};
use crate::frame::{CapturedFrame, CapturedPixels, align_even};

pub fn encodes(codec: VideoCodec) -> bool {
    codec == VideoCodec::H264
}

pub fn open_encoder(config: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    if !encodes(config.decoder.codec) {
        bail!("this PC can only encode H.264 so far");
    }
    let mut encoder = Processor::open(config)?;
    // Whatever is asked for, the first picture gets a middling quality. So that is not a real one.
    encoder.encode(&EncodeRequest {
        force_keyframe: true,
        pts: 0,
        qp: 51,
        background_qp: 51,
        damage: &[],
    })?;
    Ok(Box::new(encoder))
}

/// The screen, copied to where the processor can read it.
struct Copy {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    size: (u32, u32),
}

struct Processor {
    transform: IMFTransform,
    settings: ICodecAPI,
    config: EncoderConfig,
    copy: Option<Copy>,
    picture: Nv12,
    /// The screen as one sees it, if the monitor is turned.
    upright: Vec<u8>,
    /// Reusable downscaled BGRX buffer when the monitor size differs from the encoded size.
    scaled: Vec<u8>,
    /// Larger than any encoded picture.
    out_size: u32,
}

// SAFETY: the pipeline uses it from one thread at a time, and all of its parts live in the
// multithreaded apartment.
unsafe impl Send for Processor {}

fn setting(settings: &ICodecAPI, id: &windows::core::GUID, value: VARIANT) -> Result<()> {
    // SAFETY: both pointers are valid during the call.
    unsafe { settings.SetValue(id, &value) }.with_context(|| format!("encoder setting {id:?}"))
}

impl Processor {
    fn open(config: EncoderConfig) -> Result<Self> {
        let (width, height) = (align_even(config.width), align_even(config.height));
        // SAFETY: objects are used only while they exist, and set up in the order Microsoft asks for.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("Windows has no H.264 encoder")?;
            let settings: ICodecAPI = transform.cast()?;
            let quality = eAVEncCommonRateControlMode_Quality.0 as u32;
            setting(
                &settings,
                &CODECAPI_AVEncCommonRateControlMode,
                quality.into(),
            )?;
            // One picture in, one picture out.
            setting(&settings, &CODECAPI_AVLowLatencyMode, true.into())?;
            setting(
                &settings,
                &CODECAPI_AVEncMPVDefaultBPictureCount,
                0u32.into(),
            )?;
            // Keyframes only when asked for.
            setting(&settings, &CODECAPI_AVEncMPVGOPSize, u32::MAX.into())?;
            setting(&settings, &CODECAPI_AVEncCommonQualityVsSpeed, 33u32.into())?;

            let kind = |subtype| -> Result<IMFMediaType> {
                let kind = MFCreateMediaType()?;
                kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                let two = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
                kind.SetUINT64(&MF_MT_FRAME_SIZE, two(width, height))?;
                kind.SetUINT64(&MF_MT_FRAME_RATE, two(config.nominal_fps, 1))?;
                kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, two(1, 1))?;
                let progressive = MFVideoInterlace_Progressive.0 as u32;
                kind.SetUINT32(&MF_MT_INTERLACE_MODE, progressive)?;
                // Desktops are sRGB. Labelled as BT.709, phones would wash out dark colors.
                kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_sRGB.0 as u32)?;
                kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                Ok(kind)
            };
            let output = kind(&MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            // Ignored when quality is what counts, but it has to be there.
            output.SetUINT32(&MF_MT_AVG_BITRATE, 20_000_000)?;
            transform
                .SetOutputType(0, &output, 0)
                .context("H.264 of this size")?;
            transform.SetInputType(0, &kind(&MFVideoFormat_NV12)?, 0)?;
            let out_size = transform.GetOutputStreamInfo(0)?.cbSize;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            info!(width, height, "Encoding on the processor");
            Ok(Self {
                transform,
                settings,
                config,
                copy: None,
                picture: Nv12::new(width, height),
                upright: Vec::new(),
                scaled: Vec::new(),
                out_size: out_size.max(width * height * 3 / 2),
            })
        }
    }

    fn copy_for(&mut self, texture: &ID3D11Texture2D) -> Result<(&Copy, bool)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain queries, and a new texture on the device the other one belongs to.
        unsafe {
            texture.GetDesc(&mut desc);
            let size = (desc.Width, desc.Height);
            let context = texture.GetDevice()?.GetImmediateContext()?;
            let usable = |c: &Copy| c.size == size && c.context == context;
            let new = !self.copy.as_ref().is_some_and(usable);
            if new {
                let desc = D3D11_TEXTURE2D_DESC {
                    MipLevels: 1,
                    ArraySize: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..desc
                };
                let mut texture = None;
                texture_device(&context)?.CreateTexture2D(&desc, None, Some(&mut texture))?;
                self.copy = Some(Copy {
                    context,
                    texture: texture.context("no texture")?,
                    size,
                });
            }
            Ok((self.copy.as_ref().context("no copy")?, new))
        }
    }

    /// Takes over the parts of `data` in `areas`.
    fn convert(&mut self, data: &[u8], stride: usize, size: (u32, u32), areas: &[DamageRect]) {
        let own = (self.config.width, self.config.height);
        if size == own {
            for area in areas {
                self.picture.update(data, stride, size, *area);
            }
        } else {
            self.scaled.resize(own.0 as usize * own.1 as usize * 4, 255);
            for area in areas {
                let dst = shrink_area(data, stride, size, own, *area, &mut self.scaled);
                self.picture
                    .update(&self.scaled, own.0 as usize * 4, own, dst);
            }
        }
    }
}

fn whole(size: (u32, u32)) -> DamageRect {
    DamageRect {
        x: 0,
        y: 0,
        width: size.0 as u16,
        height: size.1 as u16,
    }
}

fn texture_device(context: &ID3D11DeviceContext) -> Result<ID3D11Device> {
    // SAFETY: a plain query.
    Ok(unsafe { context.GetDevice()? })
}

impl VideoEncoder for Processor {
    fn backend_name(&self) -> &'static str {
        "processor-h264"
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn controls_regions(&self) -> bool {
        false
    }

    fn load(&mut self, frame: &CapturedFrame<'_>, _wait: bool) -> Result<()> {
        let size = (frame.width, frame.height);
        match frame.pixels {
            CapturedPixels::None => Ok(()),
            CapturedPixels::Cpu { data, stride } => {
                self.convert(data, stride as usize, size, &[whole(size)]);
                Ok(())
            }
            CapturedPixels::Gpu(image) => {
                let turn = image.turn;
                let (copy, new) = self.copy_for(image.texture)?;
                let raw = copy.size;
                if turn.size(raw) != size {
                    bail!("the screen changed its size");
                }
                let everything = [whole(size)];
                let areas = if new { &everything } else { &frame.damage[..] };
                let (context, texture) = (copy.context.clone(), copy.texture.clone());
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: both textures have the same size and format, areas are kept inside it, and
                // the memory is read only while it is mapped.
                unsafe {
                    for area in areas {
                        let area = turn.back().area(*area, size);
                        let (x, y) = (u32::from(area.x), u32::from(area.y));
                        let part = D3D11_BOX {
                            left: x,
                            top: y,
                            front: 0,
                            right: x + u32::from(area.width),
                            bottom: y + u32::from(area.height),
                            back: 1,
                        };
                        context.CopySubresourceRegion(
                            &texture,
                            0,
                            part.left,
                            part.top,
                            0,
                            image.texture,
                            0,
                            Some(&part),
                        );
                    }
                    context.Map(&texture, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                    let stride = map.RowPitch as usize;
                    let len = stride * (raw.1 as usize - 1) + raw.0 as usize * 4;
                    let data = std::slice::from_raw_parts(map.pData.cast::<u8>(), len);
                    if turn == Turn::None {
                        self.convert(data, stride, size, areas);
                    } else {
                        let mut upright = std::mem::take(&mut self.upright);
                        upright.resize(size.0 as usize * size.1 as usize * 4, 0);
                        for area in areas {
                            let area = turn.back().area(*area, size);
                            turn.copy(data, stride, raw, area, &mut upright);
                        }
                        self.convert(&upright, size.0 as usize * 4, size, areas);
                        self.upright = upright;
                    }
                    context.Unmap(&texture, 0);
                }
                Ok(())
            }
        }
    }

    fn encode(&mut self, req: &EncodeRequest<'_>) -> Result<EncodedPacket> {
        let qp = u64::from(req.qp.min(req.background_qp).min(51));
        // The same for every kind of picture.
        setting(&self.settings, &CODECAPI_AVEncVideoEncodeQP, qp.into())?;
        if req.force_keyframe {
            setting(
                &self.settings,
                &CODECAPI_AVEncVideoForceKeyFrame,
                1u32.into(),
            )?;
        }
        // SAFETY: buffers are written only while locked and within their size.
        unsafe {
            let bytes = &self.picture.data;
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes.len() as u32)?;
            let input = MFCreateSample()?;
            input.AddBuffer(&buffer)?;
            let length = 10_000_000 / i64::from(self.config.nominal_fps.max(1));
            input.SetSampleTime(req.pts * length)?;
            input.SetSampleDuration(length)?;
            self.transform.ProcessInput(0, &input, 0)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(Some(sample.clone())),
                ..Default::default()
            }];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut output, &mut status);
            let [output] = output;
            drop(ManuallyDrop::into_inner(output.pSample));
            drop(ManuallyDrop::into_inner(output.pEvents));
            result.context("encode")?;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut from, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut from, None, Some(&mut len))?;
            let mut bitstream =
                Bytes::copy_from_slice(std::slice::from_raw_parts(from, len as usize));
            buffer.Unlock()?;
            let is_keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if is_keyframe {
                match describe(&bitstream) {
                    Ok(described) => bitstream = described,
                    Err(e) => warn!("Stream header left as it is: {e:#}"),
                }
            }
            Ok(EncodedPacket {
                bitstream,
                is_keyframe,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::PixelFormat;

    /// Runs on every Windows, the one of the automatic checks included.
    #[test]
    fn processor_follows_quality_and_keyframe_requests() {
        const W: u32 = 640;
        const H: u32 = 360;
        let config = EncoderConfig {
            decoder: VideoCodec::H264.into(),
            width: W,
            height: H,
            nominal_fps: 60,
        };
        let mut encoder = open_encoder(config).unwrap();
        // Hard to compress.
        let mut n = 1u32;
        let mut noise = || {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (n >> 24) as u8
        };
        let data: Vec<u8> = (0..W * H * 4).map(|_| noise()).collect();
        let frame = |data| CapturedFrame {
            capture_us: 0,
            pts_ns: 0,
            seq: 1,
            width: W,
            height: H,
            format: PixelFormat::Bgrx,
            pixels: CapturedPixels::Cpu {
                data,
                stride: W * 4,
            },
            has_damage_meta: false,
            damage: vec![],
            cursor: None,
        };
        let mut pts = 0;
        let mut encode = |encoder: &mut Box<dyn VideoEncoder>, qp, force_keyframe| {
            pts += 1;
            let request = EncodeRequest {
                force_keyframe,
                pts,
                qp,
                background_qp: qp,
                damage: &[],
            };
            let packet = encoder.encode(&request).unwrap();
            if packet.is_keyframe {
                // Completing it again changes nothing.
                assert_eq!(describe(&packet.bitstream).unwrap(), packet.bitstream);
            }
            (packet.bitstream.len(), packet.is_keyframe)
        };
        encoder.load(&frame(&data), true).unwrap();
        let (coarse, key) = encode(&mut encoder, 40, true);
        assert!(key);
        let (still, key) = encode(&mut encoder, 40, false);
        assert!(!key && still < coarse / 20, "{still} of {coarse}");
        let (fine, key) = encode(&mut encoder, 20, true);
        assert!(key && fine > coarse * 2, "{fine} and {coarse}");
        let (finer, key) = encode(&mut encoder, 12, false);
        assert!(!key && finer > still * 20, "refined: {finer} and {still}");
    }
}
