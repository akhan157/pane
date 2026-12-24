use std::ffi::CStr;
use std::ptr::NonNull;

use anyhow::{Result, bail};
use bytes::Bytes;
use opusic_sys as opus;

use crate::{CHANNELS, PACKET_FRAMES, PACKET_SAMPLES, SAMPLE_RATE};

const BITRATE: i32 = 96_000;
/// No packet at this bitrate comes near it, and it still fits into one datagram.
const MAX_PACKET_BYTES: usize = 1000;

fn check(code: i32) -> Result<i32> {
    if code < 0 {
        let text = unsafe { CStr::from_ptr(opus::opus_strerror(code)) };
        bail!("opus: {}", text.to_string_lossy());
    }
    Ok(code)
}

pub struct Encoder(NonNull<opus::OpusEncoder>);

// The state has no ties to the thread that created it.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut error = 0;
        let raw = unsafe {
            opus::opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as i32,
                opus::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut error,
            )
        };
        check(error)?;
        let Some(raw) = NonNull::new(raw) else {
            bail!("opus: no encoder")
        };
        let encoder = Self(raw);
        check(unsafe {
            opus::opus_encoder_ctl(raw.as_ptr(), opus::OPUS_SET_BITRATE_REQUEST, BITRATE)
        })?;
        Ok(encoder)
    }

    pub fn encode(&mut self, pcm: &[f32; PACKET_SAMPLES]) -> Result<Bytes> {
        let mut out = vec![0u8; MAX_PACKET_BYTES];
        let len = check(unsafe {
            opus::opus_encode_float(
                self.0.as_ptr(),
                pcm.as_ptr(),
                PACKET_FRAMES as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        })?;
        out.truncate(len as usize);
        Ok(out.into())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus::opus_encoder_destroy(self.0.as_ptr()) }
    }
}

pub struct Decoder(NonNull<opus::OpusDecoder>);

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self> {
        let mut error = 0;
        let raw =
            unsafe { opus::opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut error) };
        check(error)?;
        match NonNull::new(raw) {
            Some(raw) => Ok(Self(raw)),
            None => bail!("opus: no decoder"),
        }
    }

    /// Decodes one packet, or makes up a plausible continuation for a lost one.
    pub fn decode(&mut self, packet: Option<&[u8]>, pcm: &mut [f32; PACKET_SAMPLES]) -> Result<()> {
        let (data, len) = packet.map_or((std::ptr::null(), 0), |p| (p.as_ptr(), p.len() as i32));
        let frames = check(unsafe {
            opus::opus_decode_float(
                self.0.as_ptr(),
                data,
                len,
                pcm.as_mut_ptr(),
                PACKET_FRAMES as i32,
                0,
            )
        })?;
        pcm[frames as usize * CHANNELS..].fill(0.0);
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus::opus_decoder_destroy(self.0.as_ptr()) }
    }
}
