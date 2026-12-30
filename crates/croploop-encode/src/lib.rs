//! CropLoop encoder: spool → GIF, after Stop.
//!
//! Engine crate — no Tauri dependency. The one automatic encoder is
//! the dirty-rect/UI encoder approved on 2026-12-30 after Spike 4:
//! shared palette, no dithering, sub-rectangle diffs, identical-frame
//! coalescing. It beat gifski on size and speed on every synthetic
//! clip; gifski is not shipped. The trait boundary stays so a second
//! encoder can be revisited if real photographic content ever shows
//! it winning at equal readability.
//!
//! M1 ported the Spike 4 Python prototype to Rust
//! ([`DirtyRectEncoder`]); see docs/M1_ENGINE.md. The optimisation
//! pass after the first real 1080p test (26 MB for 7–10 s at
//! 20 fps) added lossy colour quantisation, a change threshold
//! against the displayed frame, adaptive palette/table size and
//! preset frame-rate caps; see docs/ENCODER.md.

use std::time::Duration;

pub mod dirty_rect;
pub mod gifwrite;
pub mod palette;

pub use dirty_rect::DirtyRectEncoder;

/// User-facing quality presets. These map to encoder settings plus
/// output scale; the user is never asked to classify content as
/// "UI" vs "smooth" (plan §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    Small,
    #[default]
    Balanced,
    Sharp,
}

/// The knobs behind a [`Quality`] preset. Exposed so tests (and a
/// future advanced settings UI) can vary one knob at a time; the
/// presets remain the supported user-facing surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncoderSettings {
    /// Output scale relative to the recorded region, in (0, 1].
    pub scale: f64,
    /// Maximum palette entries *including* the reserved transparent
    /// index, so the usable palette is `max_colors - 1`. A power of
    /// two keeps the GIF colour table and LZW minimum code size as
    /// small as the palette allows.
    pub max_colors: u16,
    /// Lossy colour quantisation step: source colours are snapped
    /// to a grid of this spacing per channel before palette building
    /// and indexing. Must be 2, 4, 8 or 16. Larger steps merge
    /// near-identical colours (video grain, gradient steps) so they
    /// share palette entries and, more importantly, stop changing
    /// between frames.
    pub quant_step: u8,
    /// Change threshold: a pixel whose quantised colour differs
    /// from the colour currently displayed by at most this much in
    /// every channel is left transparent (not redrawn). Compared
    /// against the displayed colour, not the previous source frame,
    /// so the error at any pixel is bounded by the threshold plus
    /// palette error and never accumulates drift.
    pub change_threshold: u8,
    /// Adaptive palette: when the sampled content has very many
    /// distinct quantised colours (video-like), cap the palette at
    /// 127 entries even if `max_colors` allows more. On motion
    /// content the smaller table/code size saves far more bytes
    /// than the extra colours are worth; on UI content (few
    /// thousand distinct colours) the full palette is nearly free
    /// because diff frames are small, and it keeps photos and
    /// gradients in the page faithful.
    pub adaptive_palette: bool,
    /// Frame-rate cap: frames above this rate are thinned (delay
    /// merged into the previous kept frame, total duration and the
    /// final frame preserved). 0 means no cap.
    pub max_fps: u32,
}

impl Quality {
    /// Preset settings. Trade-offs are honest and monotonic: Small
    /// gives up resolution, colours, colour precision and frame
    /// rate; Sharp keeps full resolution/rate and near-lossless
    /// colour, paying in bytes on motion content. Balanced is the
    /// default for sharing: full resolution (text stays crisp) with
    /// the lossy knobs set where they mostly eat grain and gradient
    /// churn rather than detail. See docs/ENCODER.md for measured
    /// sizes.
    pub fn settings(&self) -> EncoderSettings {
        match self {
            Quality::Small => EncoderSettings {
                // 1920x1080 -> 1280x720.
                scale: 2.0 / 3.0,
                max_colors: 64,
                quant_step: 8,
                change_threshold: 16,
                adaptive_palette: false,
                max_fps: 10,
            },
            Quality::Balanced => EncoderSettings {
                scale: 1.0,
                max_colors: 256,
                quant_step: 4,
                change_threshold: 8,
                adaptive_palette: true,
                max_fps: 15,
            },
            Quality::Sharp => EncoderSettings {
                scale: 1.0,
                max_colors: 256,
                quant_step: 4,
                change_threshold: 3,
                adaptive_palette: false,
                max_fps: 30,
            },
        }
    }

    /// Output scale relative to the recorded region.
    pub fn scale(&self) -> f64 {
        self.settings().scale
    }

    /// Maximum palette entries including the transparent index.
    pub fn max_colors(&self) -> u16 {
        self.settings().max_colors
    }
}

/// One frame handed to the encoder, already cropped and coalesced
/// by the spool reader. `delay_cs` comes from croploop-core
/// quantization and is always ≥ MIN_DELAY_CS.
#[derive(Debug, Clone)]
pub struct EncodeFrame {
    pub width: u32,
    pub height: u32,
    pub delay_cs: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct EncodeStats {
    pub frames_in: u64,
    pub frames_written: u64,
    pub bytes_written: u64,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub enum EncodeError {
    /// User cancelled from the progress UI. The spool is retained;
    /// this is not a failure of the take.
    Cancelled,
    InvalidInput(String),
    Io(std::io::Error),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncodeError::Cancelled => write!(f, "encode cancelled"),
            EncodeError::InvalidInput(m) => write!(f, "invalid encode input: {m}"),
            EncodeError::Io(e) => write!(f, "encode io error: {e}"),
        }
    }
}

impl std::error::Error for EncodeError {}

impl From<std::io::Error> for EncodeError {
    fn from(e: std::io::Error) -> Self {
        EncodeError::Io(e)
    }
}

/// An encoder consumes frames in timestamp order and writes a GIF.
/// Progress is reported as frames consumed; returning `false` from
/// the callback requests cancellation.
pub trait Encoder {
    fn name(&self) -> &'static str;

    fn encode<I, W>(
        &mut self,
        frames: I,
        quality: Quality,
        out: W,
        progress: &mut dyn FnMut(u64) -> bool,
    ) -> Result<EncodeStats, EncodeError>
    where
        I: Iterator<Item = EncodeFrame>,
        W: std::io::Write;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_presets_are_monotonic() {
        // Small must never produce larger output settings than Sharp.
        let (s, b, sh) = (
            Quality::Small.settings(),
            Quality::Balanced.settings(),
            Quality::Sharp.settings(),
        );
        assert!(s.scale <= b.scale && b.scale <= sh.scale);
        assert!(s.max_colors <= b.max_colors && b.max_colors <= sh.max_colors);
        assert!(s.quant_step >= b.quant_step && b.quant_step >= sh.quant_step);
        assert!(s.change_threshold >= b.change_threshold);
        assert!(b.change_threshold >= sh.change_threshold);
        assert!(s.max_fps <= b.max_fps && b.max_fps <= sh.max_fps);
        assert_eq!(Quality::default(), Quality::Balanced);
        assert_eq!(Quality::Small.scale(), s.scale);
        assert_eq!(Quality::Sharp.max_colors(), 256);
    }
}
