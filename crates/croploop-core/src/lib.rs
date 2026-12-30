//! CropLoop core: shared geometry and timing rules.
//!
//! Engine crate — no Tauri, no platform APIs. The timing rules here
//! are the ones validated by Spike 4 (see docs/SPIKE_RESULTS.md):
//! actual monotonic timestamps are quantized to GIF centiseconds,
//! never an assumed frame schedule. M1 ports the full Spike 4
//! timing suite; M0 establishes the types and the quantization rule.

pub mod timing;

/// A rectangle in physical pixels, origin at the top-left of the
/// capture source. The recorded region is always within one monitor
/// (plan §6); clamping to a monitor happens in the capture backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Area in pixels. Zero when either dimension is zero, which the
    /// frame UI treats as "no region selected".
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Intersection with `bounds`, or `None` when they do not overlap.
    /// Used to clamp a moving frame to its monitor while recording.
    pub fn clamped_to(&self, bounds: Region) -> Option<Region> {
        let x0 = self.x.max(bounds.x);
        let y0 = self.y.max(bounds.y);
        let x1 = (self.x + self.width as i32).min(bounds.x + bounds.width as i32);
        let y1 = (self.y + self.height as i32).min(bounds.y + bounds.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(Region::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
    }
}

/// Minimum GIF frame delay in centiseconds. Delays below 2 cs are
/// clamped up by browsers, so the encoder never emits them.
pub const MIN_DELAY_CS: u32 = 2;

/// Quantize an elapsed time to GIF centiseconds:
/// `q = round(pts_ms / 10)`. This is applied to actual capture
/// timestamps (elapsed minus paused time), so dropped frames and
/// static gaps advance the timeline instead of compressing it.
pub fn quantize_cs(elapsed_ms: u64) -> u64 {
    (elapsed_ms + 5) / 10
}

/// Delay between two quantized timestamps, honouring [`MIN_DELAY_CS`]
/// and strict monotonicity. Returns `None` when the frames land on
/// the same tick and must be coalesced into one.
pub fn frame_delay_cs(previous_q: u64, next_q: u64) -> Option<u32> {
    if next_q <= previous_q {
        return None;
    }
    let delay = next_q - previous_q;
    Some(delay.max(u64::from(MIN_DELAY_CS)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_clamps_to_monitor() {
        let monitor = Region::new(0, 0, 1920, 1080);
        let frame = Region::new(1800, 1000, 400, 300);
        assert_eq!(
            frame.clamped_to(monitor),
            Some(Region::new(1800, 1000, 120, 80))
        );
        assert_eq!(Region::new(2000, 0, 100, 100).clamped_to(monitor), None);
        assert!(Region::new(0, 0, 0, 100).is_empty());
    }

    #[test]
    fn quantization_rounds_to_centiseconds() {
        assert_eq!(quantize_cs(0), 0);
        assert_eq!(quantize_cs(4), 0);
        assert_eq!(quantize_cs(5), 1);
        assert_eq!(quantize_cs(100), 10);
        // 2 minutes at the boundary: duration error stays ≤5 ms.
        assert_eq!(quantize_cs(120_000), 12_000);
    }

    #[test]
    fn delays_are_strictly_increasing_with_minimum() {
        assert_eq!(frame_delay_cs(10, 10), None); // same tick: coalesce
        assert_eq!(frame_delay_cs(10, 9), None); // never go backwards
        assert_eq!(frame_delay_cs(10, 11), Some(MIN_DELAY_CS));
        assert_eq!(frame_delay_cs(10, 25), Some(15));
    }
}
