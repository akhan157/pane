//! What this PC lacks to show its screen, in words for its owner.

use tracing::debug;

use super::{capture, gpu};

/// None if everything is there, or if it could not be found out.
pub fn missing() -> Option<String> {
    let has = |name: &str, value: &str| {
        std::env::var(name).is_ok_and(|v| v.split(':').any(|v| v.eq_ignore_ascii_case(value)))
    };
    let plasma = has("XDG_CURRENT_DESKTOP", "KDE");
    let capture = capture::is_offered()
        .inspect_err(|err| debug!("Cannot ask the desktop what it offers: {err:#}"))
        .unwrap_or(true);
    if !capture {
        return Some(no_capture(plasma).into());
    }
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    (!gpu::can_encode()).then(|| no_encoder(gpu::has_nvidia(), is_fedora(&release)).into())
}

fn no_capture(plasma: bool) -> &'static str {
    if plasma {
        // It reads the permission from Pane's launcher entry, and hides the feature without it.
        "KDE does not let Pane show the screen yet. Log out and in again."
    } else {
        "Pane needs KDE Plasma 6 on Wayland, and this is another desktop."
    }
}

fn no_encoder(nvidia: bool, fedora: bool) -> &'static str {
    match (nvidia, fedora) {
        (true, _) => {
            "The graphics card cannot make video yet. Install Nvidia's own driver, then restart the PC."
        }
        (false, true) => {
            "The graphics card cannot make video yet, because Fedora leaves that out. Install ffmpeg-libs and \
             mesa-va-drivers-freeworld (AMD) or intel-media-driver (Intel) from RPM Fusion, then restart the PC."
        }
        (false, false) => {
            "The graphics card cannot make video yet. Install its VA-API driver, then restart the PC. \
             Very old cards have no encoder."
        }
    }
}

fn is_fedora(os_release: &str) -> bool {
    os_release
        .lines()
        .filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE=")))
        .flat_map(|ids| ids.trim_matches('"').split(' '))
        .any(|id| id == "fedora")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fedora_and_what_is_made_from_it() {
        assert!(is_fedora("NAME=\"Fedora Linux\"\nID=fedora\n"));
        assert!(is_fedora("ID=nobara\nID_LIKE=\"rhel fedora\"\n"));
        assert!(!is_fedora("ID=cachyos\nID_LIKE=arch\nHOME_URL=fedora\n"));
        assert!(!is_fedora(""));
    }
}
