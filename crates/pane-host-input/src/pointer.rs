//! Where a position on the streamed screen is on the whole desktop.

pub const ABS_MAX: u16 = 65535;

/// Maps normalized `(0..=65535)` coordinates on a specific captured
/// output into normalized `(0..=65535)` coordinates across the combined
/// multi-monitor desktop bounding box, which is what absolute pointers use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerOutputMapping {
    pub output_x: i32,
    pub output_y: i32,
    pub output_w: u32,
    pub output_h: u32,
    pub desktop_min_x: i32,
    pub desktop_min_y: i32,
    pub desktop_w: u32,
    pub desktop_h: u32,
}

impl PointerOutputMapping {
    /// Returns `true` when the target output already covers the full desktop
    /// (single-monitor setup), so coordinates pass through unchanged.
    pub fn is_identity(&self) -> bool {
        self.output_x == self.desktop_min_x
            && self.output_y == self.desktop_min_y
            && self.output_w == self.desktop_w
            && self.output_h == self.desktop_h
    }

    /// Remaps normalized `(norm_x, norm_y)` (`0..=65535`) within the captured
    /// output into normalized desktop coordinates (`0..=65535`).
    pub fn map_norm(&self, norm_x: u16, norm_y: u16) -> (u16, u16) {
        if self.output_w == 0 || self.output_h == 0 || self.desktop_w == 0 || self.desktop_h == 0 {
            return (norm_x, norm_y);
        }
        if self.is_identity() {
            return (norm_x, norm_y);
        }
        let u = f64::from(norm_x) / f64::from(ABS_MAX);
        let v = f64::from(norm_y) / f64::from(ABS_MAX);
        let logical_x = f64::from(self.output_x) + u * f64::from(self.output_w);
        let logical_y = f64::from(self.output_y) + v * f64::from(self.output_h);
        let dx = ((logical_x - f64::from(self.desktop_min_x)) / f64::from(self.desktop_w))
            .clamp(0.0, 1.0);
        let dy = ((logical_y - f64::from(self.desktop_min_y)) / f64::from(self.desktop_h))
            .clamp(0.0, 1.0);
        (
            (dx * f64::from(ABS_MAX)).round() as u16,
            (dy * f64::from(ABS_MAX)).round() as u16,
        )
    }

    /// Computes a [`PointerOutputMapping`] from a slice of `(name, x, y, w, h)`
    /// logical output geometries, matching `target_output_name` by exact name
    /// or suffix/substring (handling KWin's `Virtual-Pane-Virtual` vs `Pane-Virtual`).
    pub fn from_logical_outputs(
        outputs: &[(String, i32, i32, u32, u32)],
        target_output_name: &str,
    ) -> Option<Self> {
        let valid: Vec<&(String, i32, i32, u32, u32)> = outputs
            .iter()
            .filter(|(_, _, _, w, h)| *w > 0 && *h > 0)
            .collect();
        if valid.is_empty() {
            return None;
        }
        let min_x = valid.iter().map(|(_, x, _, _, _)| *x).min()?;
        let min_y = valid.iter().map(|(_, _, y, _, _)| *y).min()?;
        let max_x = valid
            .iter()
            .map(|(_, x, _, w, _)| i64::from(*x) + i64::from(*w))
            .max()?;
        let max_y = valid
            .iter()
            .map(|(_, _, y, _, h)| i64::from(*y) + i64::from(*h))
            .max()?;
        let desktop_w = u32::try_from((max_x - i64::from(min_x)).max(1)).ok()?;
        let desktop_h = u32::try_from((max_y - i64::from(min_y)).max(1)).ok()?;

        let target = valid
            .iter()
            .find(|(name, _, _, _, _)| name == target_output_name)
            .or_else(|| {
                valid.iter().find(|(name, _, _, _, _)| {
                    !target_output_name.is_empty()
                        && (name.contains(target_output_name)
                            || target_output_name.contains(name.as_str()))
                })
            })?;

        Some(Self {
            output_x: target.1,
            output_y: target.2,
            output_w: target.3,
            output_h: target.4,
            desktop_min_x: min_x,
            desktop_min_y: min_y,
            desktop_w,
            desktop_h,
        })
    }
}

/// The screen a client controls.
#[derive(Debug, Clone)]
pub struct InputTarget {
    pub logical_width: u32,
    pub logical_height: u32,
    pub mapping: Option<PointerOutputMapping>,
    /// Name of the separate desktop, if it is one. Nothing may reach the main desktop then.
    pub separate_desktop: Option<String>,
}
