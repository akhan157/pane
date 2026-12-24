use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use pane_proto::{DamageRect, Decoder, VideoCodec};

use crate::frame::CapturedFrame;

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub decoder: Decoder,
    pub width: u32,
    pub height: u32,
    pub nominal_fps: u32,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            decoder: VideoCodec::Hevc.into(),
            width: 1920,
            height: 1080,
            nominal_fps: 60,
        }
    }
}

/// How to encode the currently loaded frame.
#[derive(Debug, Clone)]
pub struct EncodeRequest<'a> {
    pub force_keyframe: bool,
    pub pts: i64,
    /// QP for `damage` (or for the whole frame when `damage` is empty).
    pub qp: u8,
    /// QP for everything outside `damage`. Blocks there are mostly skipped, but must not be coarser
    /// than they already are on screen: see `QualityPolicy::choose`.
    pub background_qp: u8,
    pub damage: &'a [DamageRect],
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub bitstream: Bytes,
    pub is_keyframe: bool,
}

/// Hardware video encoder. Loading a frame and encoding it are separate steps, so that a frame can
/// be kept while the network is busy, and re-encoded at finer quality once motion stops.
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn dimensions(&self) -> (u32, u32);
    /// Whether `encode` can treat `damage` differently from the rest. If not, it uses the finer of
    /// the two QPs for everything.
    fn controls_regions(&self) -> bool;
    /// With `wait`, blocks until the source buffer is no longer needed. Pass `false` only when
    /// `encode` follows immediately, since that waits as well.
    fn load(&mut self, frame: &CapturedFrame<'_>, wait: bool) -> Result<()>;
    fn encode(&mut self, req: &EncodeRequest<'_>) -> Result<EncodedPacket>;
}

// ============================================================================
// HEVC / H.264 Annex-B NAL & SPS zero-reorder verification parser
// ============================================================================

/// Extracts Annex-B NAL units (stripping 3-byte `00 00 01` and 4-byte `00 00 00 01` start codes).
pub fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nals.push(&data[payload_start..payload_end]);
        }
    }
    nals
}

pub(crate) fn remove_emulation_prevention(nal_body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal_body.len());
    let mut zeros = 0u8;
    for &b in nal_body {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        if byte_idx >= self.data.len() {
            bail!("unexpected end of SPS RBSP");
        }
        self.bit_pos += 1;
        Ok(((self.data[byte_idx] >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Result<u32> {
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Ok(val)
    }

    fn skip_bits(&mut self, n: usize) -> Result<()> {
        if self.bit_pos + n > self.data.len() * 8 {
            bail!("unexpected end of SPS RBSP while skipping {n} bits");
        }
        self.bit_pos += n;
        Ok(())
    }

    fn read_ue(&mut self) -> Result<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                bail!("invalid Exp-Golomb code in SPS");
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Ok(((1u32 << leading_zeros) - 1) + suffix)
    }
}

/// Parses an HEVC Annex-B keyframe bitstream and returns the maximum
/// `sps_max_num_reorder_pics` across all sub-layers in the SPS NAL (type 33).
///
/// For ultra-low-latency Android `AMediaCodec` output, this MUST be `0`.
pub fn parse_hevc_sps_max_num_reorder_pics(bitstream: &[u8]) -> Result<u32> {
    let nals = split_annexb_nals(bitstream);
    let sps = nals
        .into_iter()
        .find(|nal| nal.len() >= 2 && ((nal[0] >> 1) & 0x3f) == 33)
        .ok_or_else(|| anyhow!("no HEVC SPS (NAL type 33) found in bitstream"))?;

    let rbsp = remove_emulation_prevention(&sps[2..]);
    let mut r = BitReader::new(&rbsp);

    let _sps_video_parameter_set_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    let _sps_temporal_id_nesting_flag = r.read_bit()?;

    // profile_tier_level(1, max_sub_layers_minus1):
    // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5)
    // + general_profile_compatibility_flag[32] + general_constraint_indicator(48)
    // + general_level_idc(8) = 96 bits
    r.skip_bits(96)?;

    let mut sub_layer_profile_present = Vec::with_capacity(max_sub_layers_minus1);
    let mut sub_layer_level_present = Vec::with_capacity(max_sub_layers_minus1);
    for _ in 0..max_sub_layers_minus1 {
        sub_layer_profile_present.push(r.read_bit()? != 0);
        sub_layer_level_present.push(r.read_bit()? != 0);
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip_bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_layer_profile_present[i] {
            r.skip_bits(88)?;
        }
        if sub_layer_level_present[i] {
            r.skip_bits(8)?;
        }
    }

    let _sps_seq_parameter_set_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc == 3 {
        let _separate_colour_plane_flag = r.read_bit()?;
    }
    let _pic_width_in_luma_samples = r.read_ue()?;
    let _pic_height_in_luma_samples = r.read_ue()?;
    let conformance_window_flag = r.read_bit()? != 0;
    if conformance_window_flag {
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
    }
    let _bit_depth_luma_minus8 = r.read_ue()?;
    let _bit_depth_chroma_minus8 = r.read_ue()?;
    let _log2_max_pic_order_cnt_lsb_minus4 = r.read_ue()?;

    let ordering_info_present = r.read_bit()? != 0;
    let start_layer = if ordering_info_present {
        0
    } else {
        max_sub_layers_minus1
    };

    let mut max_reorder = 0u32;
    for _ in start_layer..=max_sub_layers_minus1 {
        let _max_dec_pic_buffering_minus1 = r.read_ue()?;
        let num_reorder_pics = r.read_ue()?;
        let _max_latency_increase_plus1 = r.read_ue()?;
        max_reorder = max_reorder.max(num_reorder_pics);
    }

    Ok(max_reorder)
}
