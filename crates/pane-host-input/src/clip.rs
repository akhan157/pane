//! What travels between the clipboards, on every system.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

/// Gets the bytes of an image, which may take a while, or `None` if it is gone.
pub type ImageSource = Arc<dyn Fn() -> Option<Vec<u8>> + Send + Sync>;

/// Something the user copied on this PC.
#[derive(Clone)]
pub enum Copied {
    Text(String),
    Image(CopiedImage),
}

#[derive(Clone)]
pub struct CopiedImage {
    pub id: u32,
    pub mime: String,
    pub read: ImageSource,
}

/// Understood by both sides, best first: screenshots of text should stay sharp.
pub const IMAGE_MIMES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// Unlike any number given out before, also by an earlier run of the daemon.
pub fn next_image_id() -> u32 {
    static NEXT: OnceLock<AtomicU32> = OnceLock::new();
    NEXT.get_or_init(|| {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
        AtomicU32::new(now.as_millis() as u32)
    })
    .fetch_add(1, Ordering::Relaxed)
}
