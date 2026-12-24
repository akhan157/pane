//! Encoder for `trial/trial.py`: `trial_vaapi RENDER_NODE FRAMES WIDTH HEIGHT PLAN OUT.hevc OUT.csv`.
#[cfg(target_os = "linux")]
mod trial {
    use std::fmt::Write as _;
    use std::fs;
    use std::time::Instant;

    use anyhow::{Context, Result, bail};
    use pane_host_video::linux::vaapi::VaapiEncoder;
    use pane_host_video::{EncodeRequest, EncoderConfig, VideoEncoder};
    use pane_proto::{DamageRect, VideoCodec};

    pub fn main() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let [node, frames, width, height, plan, out, csv] = &args[..] else {
            bail!("wrong arguments");
        };
        let (width, height): (u32, u32) = (width.parse()?, height.parse()?);
        let frames = fs::read(frames)?;
        let mut encoder = VaapiEncoder::open(
            node.as_ref(),
            EncoderConfig {
                decoder: VideoCodec::Hevc.into(),
                width,
                height,
                nominal_fps: 60,
            },
        )?;
        let (mut stream, mut times) = (Vec::new(), String::new());
        for (pts, line) in fs::read_to_string(plan)?.lines().enumerate() {
            let n: Vec<u32> = line
                .split(' ')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .context("plan")?;
            let damage = [DamageRect {
                x: n[4] as u16,
                y: n[5] as u16,
                width: n[6] as u16,
                height: n[7] as u16,
            }];
            let size = (width * height * 4) as usize;
            let picture = &frames[n[0] as usize * size..][..size];
            encoder.load_cpu_bgra(picture, width * 4, false)?;
            // Without the upload, which real sessions do not need.
            let start = Instant::now();
            let packet = encoder.encode(&EncodeRequest {
                force_keyframe: n[1] == 1,
                pts: pts as i64,
                qp: n[2] as u8,
                background_qp: n[3] as u8,
                damage: if n[6] == 0 { &[] } else { &damage },
            })?;
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            writeln!(times, "{},{ms:.2}", packet.bitstream.len())?;
            stream.extend_from_slice(&packet.bitstream);
        }
        fs::write(out, stream)?;
        fs::write(csv, times)?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
use trial::main;

#[cfg(not(target_os = "linux"))]
fn main() {}
