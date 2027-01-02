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
//! preset frame-rate caps. A second pass, after files were still
//! reported big at 1080p/20 fps, made the lossy knobs
//! content-adaptive: video-like ("busy") content gets a smaller
//! palette, a perceptual change threshold and a lower frame-rate
//! cap, while UI-like content keeps the crisp settings; see
//! docs/ENCODER.md.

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
    /// from the colour currently displayed by at most this much is
    /// left transparent (not redrawn). Compared against the
    /// displayed colour, not the previous source frame, so the
    /// error at any pixel is bounded by the threshold plus palette
    /// error and never accumulates drift. The metric is per
    /// `perceptual_threshold`. A non-zero threshold still leaves a
    /// visible contour where suppressed pixels meet redrawn ones
    /// (ghosting/shading behind moving content, seen on hardware
    /// in every preset at the beta.3 values), so the presets keep
    /// it small; Sharp's 3 bounds any stale pixel to a perceptual
    /// difference of 3, below a visible contour, and measured
    /// essentially the beta.4 (threshold 0) PSNR at beta.3 sizes.
    pub change_threshold: u8,
    /// Change-threshold metric. `false`: the largest single-channel
    /// difference must exceed the threshold — right for UI content,
    /// where colours are exact and any channel change is real
    /// detail (measured smaller on UI clips). `true`: a
    /// luma-weighted RMS difference (weights 3/4/2 for R/G/B, the
    /// same weights as nearest-colour mapping) must exceed the
    /// threshold, so a large blue-only drift is tolerated while a
    /// smaller green/luma change redraws — right where grain and
    /// chroma churn dominate.
    pub perceptual_threshold: bool,
    /// Content-adaptive ("busy") settings: when the sampled content
    /// has very many distinct quantised colours (video-like; the
    /// benchmark motion/mixed/smooth clips measure ~90–105k, UI and
    /// docs clips under 6k), the `busy_*` knobs below replace the
    /// base ones. On motion content a smaller palette/table, a
    /// perceptual threshold and a lower frame-rate cap save far
    /// more bytes than they cost in fidelity; on UI content the
    /// full palette and frame rate are nearly free because diff
    /// frames are small, and they keep text and photos faithful.
    pub adaptive_palette: bool,
    /// Palette cap (including transparent) for busy content.
    pub busy_max_colors: u16,
    /// Change threshold for busy content, always in the perceptual
    /// (weighted RMS) metric: busy content is exactly where grain
    /// and chroma churn make the max-channel metric wasteful.
    pub busy_change_threshold: u8,
    /// Frame-rate cap for busy content.
    pub busy_max_fps: u32,
    /// Frame-rate cap: frames above this rate are thinned (delay
    /// merged into the previous kept frame, total duration and the
    /// final frame preserved). 0 means no cap.
    pub max_fps: u32,
}

impl Quality {
    /// Preset settings. Trade-offs are honest and monotonic: Small
    /// gives up resolution and frame rate; Sharp keeps full
    /// resolution/rate and near-lossless colour, paying in bytes
    /// on motion content. Balanced is the default for sharing:
    /// full resolution (text stays crisp), UI-like content encoded
    /// as before, and video-like content switched to the busy
    /// knobs (63-entry palette, perceptual threshold 14, 12 fps
    /// cap) which roughly halve motion files.
    ///
    /// Beta.5 rebalance: beta.3 thresholds (Sharp 5, Balanced
    /// 8/18, Small 16/20) ghosted on hardware; beta.4 (0, 4/10,
    /// 8/12) fixed quality but grew busy Balanced files 13–15%
    /// and Small was still unusable, which pointed at its palette
    /// rather than its threshold. The values below sit between:
    /// measured sizes are at or near beta.3 on most clips with
    /// beta.4 PSNR, and Small's base palette doubles to 127
    /// usable colours (busy content keeps 63, where the larger
    /// palette measured +30% size). See docs/ENCODER.md for the
    /// beta.3/beta.4/beta.5 table.
    pub fn settings(&self) -> EncoderSettings {
        match self {
            Quality::Small => EncoderSettings {
                // 1920x1080 -> 960x540.
                scale: 0.5,
                // 127 usable colours for UI-like content: at 63
                // Small read as unusable on hardware even after
                // the beta.4 threshold cut, and doubling the base
                // palette measured +0.3–0.9 dB on UI/docs clips
                // for +10–13% size. Busy content keeps 63, where
                // 127 measured +29–33% size.
                max_colors: 128,
                quant_step: 4,
                change_threshold: 12,
                perceptual_threshold: true,
                adaptive_palette: true,
                busy_max_colors: 64,
                busy_change_threshold: 16,
                busy_max_fps: 8,
                max_fps: 10,
            },
            Quality::Balanced => EncoderSettings {
                scale: 1.0,
                max_colors: 256,
                quant_step: 4,
                change_threshold: 4,
                perceptual_threshold: false,
                adaptive_palette: true,
                busy_max_colors: 64,
                busy_change_threshold: 14,
                busy_max_fps: 12,
                max_fps: 15,
            },
            Quality::Sharp => EncoderSettings {
                scale: 1.0,
                max_colors: 256,
                quant_step: 4,
                // 3, between beta.3's ghosting 5 and beta.4's 0:
                // beta.4 PSNR at beta.3 sizes on the benchmark,
                // and any stale pixel is bounded to a perceptual
                // difference of 3.
                change_threshold: 3,
                perceptual_threshold: true,
                adaptive_palette: false,
                busy_max_colors: 256,
                busy_change_threshold: 3,
                busy_max_fps: 30,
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

    /// Predicted final GIF size as a fraction of spool bytes,
    /// calibrated on the encoder benchmark (geometric mean of
    /// GIF/spool across the six benchmark clips at the beta.5
    /// settings; see docs/ENCODER.md). This is a rough estimate
    /// for the while-recording size label, not a promise: the
    /// measured per-clip ratio spans roughly 0.01–0.53 (Small),
    /// 0.09–2.0 (Balanced) and 0.30–2.6 (Sharp), because the
    /// lossless spool compresses flat UI far better than GIF
    /// does, while lossy preset thinning/palette cuts busy
    /// content far below its spool. Capture frame rate moves it
    /// too: recording faster than the preset cap grows the spool
    /// without growing the GIF. Label it approximate in the UI.
    pub fn predicted_gif_ratio(&self) -> f64 {
        match self {
            Quality::Small => 0.10,
            Quality::Balanced => 0.35,
            Quality::Sharp => 0.62,
        }
    }

    /// Predicted final GIF bytes from spool bytes so far, using
    /// [`Quality::predicted_gif_ratio`] (always below 1, so the
    /// prediction never exceeds the spool size and cannot
    /// overflow).
    pub fn predicted_gif_bytes(&self, spool_bytes: u64) -> u64 {
        (spool_bytes as f64 * self.predicted_gif_ratio()).round() as u64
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
        assert!(s.busy_max_colors <= b.busy_max_colors);
        assert!(b.busy_max_colors <= sh.busy_max_colors);
        assert!(s.busy_change_threshold >= b.busy_change_threshold);
        assert!(b.busy_change_threshold >= sh.busy_change_threshold);
        assert!(s.busy_max_fps <= b.busy_max_fps);
        assert!(b.busy_max_fps <= sh.busy_max_fps);
        assert!(s.max_fps <= b.max_fps && b.max_fps <= sh.max_fps);
        assert_eq!(Quality::default(), Quality::Balanced);
        assert_eq!(Quality::Small.scale(), s.scale);
        assert_eq!(Quality::Sharp.max_colors(), 256);
    }

    #[test]
    fn beta5_preset_thresholds_and_small_palette_are_pinned() {
        // The beta.5 rebalance is a measured compromise between
        // beta.3 (ghosting, right sizes) and beta.4 (clean,
        // larger, Small unusable); pin the exact knobs so a
        // casual tweak has to re-run the benchmark table in
        // docs/ENCODER.md instead of drifting silently.
        let (s, b, sh) = (
            Quality::Small.settings(),
            Quality::Balanced.settings(),
            Quality::Sharp.settings(),
        );
        assert_eq!((sh.change_threshold, sh.busy_change_threshold), (3, 3));
        assert_eq!((b.change_threshold, b.busy_change_threshold), (4, 14));
        assert_eq!((s.change_threshold, s.busy_change_threshold), (12, 16));
        // Small usability fix: doubled base palette, busy kept.
        assert_eq!((s.max_colors, s.busy_max_colors), (128, 64));
        assert_eq!(s.scale, 0.5);
    }

    #[test]
    fn predicted_gif_bytes_scales_with_preset() {
        // Calibrated ratios (docs/ENCODER.md): monotonic in
        // preset, linear in spool bytes, and zero spool
        // predicts zero.
        let spool = 10_000_000u64;
        assert_eq!(Quality::Small.predicted_gif_bytes(spool), 1_000_000);
        assert_eq!(Quality::Balanced.predicted_gif_bytes(spool), 3_500_000);
        assert_eq!(Quality::Sharp.predicted_gif_bytes(spool), 6_200_000);
        assert_eq!(Quality::Balanced.predicted_gif_bytes(0), 0);
        assert!(Quality::Sharp.predicted_gif_bytes(u64::MAX) < u64::MAX);
        assert!(
            Quality::Small.predicted_gif_ratio() < Quality::Balanced.predicted_gif_ratio()
                && Quality::Balanced.predicted_gif_ratio() < Quality::Sharp.predicted_gif_ratio()
        );
    }

    #[test]
    fn preset_sizes_are_ordered_on_busy_content() {
        // Relative-size regression on a busy (video-like)
        // fixture: deterministic per-frame noise, so every
        // preset sees tens of thousands of distinct colours and
        // Balanced takes its busy knobs (smaller palette,
        // perceptual threshold, 12 fps cap) while Sharp keeps
        // full rate and redraws everything. The assertions are
        // deliberately tolerant ratios, not exact byte counts:
        // encoder tuning may move the sizes, but Small must
        // stay well under Balanced (half resolution) and
        // Balanced well under Sharp (busy knobs) — an ordering
        // inversion or a lost busy/scale knob is the regression
        // this pins, not a few percent of drift.
        let frames: Vec<EncodeFrame> = (0..21u32)
            .map(|seed| {
                let mut bgra = Vec::with_capacity(192 * 192 * 4);
                for i in 0..192u32 * 192 {
                    let h = (i ^ seed.wrapping_mul(0x9e37_79b9)).wrapping_mul(2_654_435_761);
                    bgra.extend_from_slice(&[
                        (h >> 8) as u8,
                        (h >> 16) as u8,
                        (h >> 24) as u8,
                        255,
                    ]);
                }
                EncodeFrame {
                    width: 192,
                    height: 192,
                    delay_cs: 5,
                    bgra,
                }
            })
            .collect();
        let size = |quality: Quality| {
            let mut enc = DirtyRectEncoder::new();
            let mut out = Vec::new();
            enc.encode(frames.clone().into_iter(), quality, &mut out, &mut |_| true)
                .unwrap();
            out.len()
        };
        let (small, balanced, sharp) = (
            size(Quality::Small),
            size(Quality::Balanced),
            size(Quality::Sharp),
        );
        assert!(
            small * 2 <= balanced,
            "Small ({small}) should be at most half of Balanced ({balanced}) on busy content"
        );
        assert!(
            balanced * 4 <= sharp * 3,
            "Balanced ({balanced}) should be at most three quarters of Sharp ({sharp}) on busy content"
        );
    }
}
