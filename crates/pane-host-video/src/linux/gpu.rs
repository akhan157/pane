//! Which graphics card encodes, and how.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tracing::{info, warn};

use super::nvenc::{self, NvencEncoder};
use super::vaapi::{VaapiEncoder, probe_vaapi_encoder};
use crate::encoder::{EncoderConfig, VideoEncoder};

/// Buffers without tiling, and buffers whose layout only the driver knows.
const LINEAR: u64 = 0;
const IMPLICIT: u64 = 0x00ff_ffff_ffff_ffff;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Method {
    /// AMD and Intel.
    Vaapi,
    /// With the memory layouts the card can read.
    Nvenc { modifiers: Vec<u64> },
}

#[derive(Debug, Clone)]
struct Gpu {
    node: PathBuf,
    method: Method,
    /// False if no card can encode, and this one is only a guess.
    works: bool,
    /// Whether any card is from Nvidia.
    nvidia: bool,
}

/// The card that draws the desktop, or else the first one that can encode. Cards are looked at only
/// once; their numbers may change between boots, but not during one.
fn gpu() -> &'static Gpu {
    static GPU: OnceLock<Gpu> = OnceLock::new();
    GPU.get_or_init(|| {
        let mut cards: Vec<Card> = std::fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
            .map(|e| Card::read(&e.path()))
            .collect();
        order(&mut cards);
        let nvidia = cards.iter().any(|c| c.nvidia);
        cards
            .into_iter()
            .find_map(|card| {
                let method = card.method()?;
                Some(Gpu {
                    node: card.node,
                    method,
                    works: true,
                    nvidia,
                })
            })
            .unwrap_or_else(|| Gpu {
                node: PathBuf::from("/dev/dri/renderD128"),
                method: Method::Vaapi,
                works: false,
                nvidia,
            })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    node: PathBuf,
    nvidia: bool,
    /// The one the firmware showed its picture on, which KWin draws with.
    primary: bool,
    has_monitor: bool,
}

/// On a laptop with two cards, monitors may hang on both; KWin still draws on the primary one.
fn order(cards: &mut [Card]) {
    cards.sort_by_key(|c| {
        (
            !(c.primary && c.has_monitor),
            !c.has_monitor,
            c.node.clone(),
        )
    });
}

impl Card {
    /// `sysfs` is `/sys/class/drm/renderDNNN`; its device also lists `cardN/cardN-CONNECTOR/status`.
    fn read(sysfs: &Path) -> Self {
        let list = |dir: PathBuf| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
        };
        let is = |file: PathBuf, value: &str| {
            std::fs::read_to_string(file).is_ok_and(|s| s.trim() == value)
        };
        Self {
            node: Path::new("/dev/dri").join(sysfs.file_name().unwrap_or_default()),
            nvidia: is(sysfs.join("device/vendor"), "0x10de"),
            primary: is(sysfs.join("device/boot_vga"), "1"),
            has_monitor: list(sysfs.join("device/drm"))
                .flat_map(list)
                .any(|c| is(c.join("status"), "connected")),
        }
    }

    fn method(&self) -> Option<Method> {
        if !self.nvidia {
            return probe_vaapi_encoder(&self.node)
                .is_ok_and(|p| p.hevc_enc || p.h264_enc)
                .then_some(Method::Vaapi);
        }
        match nvenc::modifiers(&self.node) {
            Ok(modifiers) => Some(Method::Nvenc { modifiers }),
            Err(err) => {
                warn!(node = %self.node.display(), "Cannot encode on the Nvidia card: {err:#}");
                None
            }
        }
    }
}

pub fn can_encode() -> bool {
    gpu().works
}

pub fn has_nvidia() -> bool {
    gpu().nvidia
}

/// The card that encodes.
pub fn default_render_node() -> PathBuf {
    gpu().node.clone()
}

/// Whether the encoder ever read a screen buffer in place, and whether to stop trying.
static READ_IN_PLACE: AtomicBool = AtomicBool::new(false);
static COPY: AtomicBool = AtomicBool::new(false);

/// Notes whether the encoder could read a screen buffer in place. If it never could, the next capture
/// asks for frames in ordinary memory; a later failure is an accident that a new capture mends.
pub fn gpu_buffer_read(ok: bool) {
    if ok {
        READ_IN_PLACE.store(true, Ordering::Relaxed);
    } else if !READ_IN_PLACE.load(Ordering::Relaxed) && !COPY.swap(true, Ordering::Relaxed) {
        warn!("Copying the screen through ordinary memory from now on, which takes longer");
    }
}

/// Memory layouts the encoder can read, best first. None: only frames in ordinary memory.
pub fn buffer_modifiers() -> Vec<u64> {
    if COPY.load(Ordering::Relaxed) {
        return Vec::new();
    }
    match &gpu().method {
        Method::Vaapi => vec![LINEAR, IMPLICIT],
        Method::Nvenc { modifiers } => modifiers.clone(),
    }
}

pub fn open_encoder(config: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    let gpu = gpu();
    Ok(match gpu.method {
        Method::Vaapi => Box::new(VaapiEncoder::open(&gpu.node, config)?),
        Method::Nvenc { .. } => Box::new(NvencEncoder::open(&gpu.node, config)?),
    })
}

/// What `paned probe` says about it.
pub fn describe() -> String {
    let gpu = gpu();
    info!(?gpu, "Encoding card");
    match &gpu.method {
        Method::Vaapi => format!("VA-API on {}", gpu.node.display()),
        Method::Nvenc { modifiers } => format!(
            "NVENC on {} ({} buffer layouts)",
            gpu.node.display(),
            modifiers.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(n: u32, nvidia: bool, primary: bool, has_monitor: bool) -> Card {
        Card {
            node: PathBuf::from(format!("/dev/dri/renderD{n}")),
            nvidia,
            primary,
            has_monitor,
        }
    }

    fn first(mut cards: Vec<Card>) -> PathBuf {
        order(&mut cards);
        cards.remove(0).node
    }

    #[test]
    fn the_card_that_draws_the_desktop_encodes() {
        let node = |n: u32| PathBuf::from(format!("/dev/dri/renderD{n}"));
        // A PC whose processor graphics are unused.
        let pc = vec![card(128, false, false, false), card(129, true, true, true)];
        assert_eq!(first(pc), node(129));
        // A laptop with its own display on Intel and a monitor on Nvidia.
        let laptop = vec![card(128, true, false, true), card(129, false, true, true)];
        assert_eq!(first(laptop), node(129));
        // The monitor was plugged into the other card.
        let moved = vec![card(128, false, true, false), card(129, true, false, true)];
        assert_eq!(first(moved), node(129));
        // A server without any.
        let server = vec![
            card(129, true, false, false),
            card(128, false, false, false),
        ];
        assert_eq!(first(server), node(128));
    }
}
