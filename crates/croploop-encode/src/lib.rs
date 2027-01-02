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
    /// Frame-rate cap for busy content, calibrated at capture
    /// rates of 10 fps and above. Below that rate the encoder
    /// scales the cap down in proportion (floored at half), so
    /// a 5 fps capture thins Small busy content to 3 fps rather
    /// than not thinning it at all; see `dirty_rect`.
    pub busy_max_fps: u32,
    /// Frame-rate cap: frames above this rate are thinned (delay
    /// merged into the previous kept frame, total duration and the
    /// final frame preserved). 0 means no cap.
    pub max_fps: u32,
}

impl Quality {
    /// Preset settings. Trade-offs are honest and monotonic in
    /// file size: every preset keeps full resolution (text stays
    /// crisp); Small gives up frame rate and tolerates a little
    /// more colour drift, Sharp keeps full rate and near-lossless
    /// colour, paying in bytes on motion content. Balanced is the
    /// default for sharing: UI-like content encoded as before,
    /// and video-like content switched to the busy knobs
    /// (63-entry palette, perceptual threshold 14, 12 fps cap)
    /// which roughly halve motion files. Halving the dimensions
    /// is no longer a preset; it is the explicit
    /// [`MakeSmallerMode::HalfDimensions`] copy a user asks for
    /// after recording, labelled as such.
    ///
    /// Beta.6 Small: the half-resolution Small of earlier betas
    /// read as unusable on hardware (soft text, washed colour),
    /// so Small is now full-resolution gentle compression with a
    /// quality floor — thresholds at most 6 base / 10 busy
    /// (below the ghosting values of beta.3), palette 256 base /
    /// 128 busy (never the washed-out 63) — and the size saving
    /// comes from the frame-rate caps (8 fps, 6 busy). Measured
    /// against Balanced on the benchmark: docs 1,132 vs
    /// 1,410 KiB at the same 42.2 dB PSNR, ui1080 2,885 vs
    /// 4,863 KiB at 40.8 vs 41.9 dB, mixed1080 5,838 vs
    /// 7,359 KiB at 34.3 vs 32.3 dB (the 127-colour busy palette
    /// beats Balanced's 63 on quality; the 6 fps busy cap is
    /// what keeps the file smaller despite it — at 8 fps busy
    /// Small measured *larger* than Balanced on mixed1080).
    /// The cap is proportional at low capture rates: at the
    /// lowest offered rate, 5 fps, an unscaled 6 fps cap would
    /// not thin at all and the larger busy palette made Small
    /// larger than Balanced there too (573,915 vs 459,511
    /// bytes on the busy fixture), so below a 10 fps capture
    /// the busy cap scales down with the capture rate (3 fps
    /// at 5 fps capture, 355,361 bytes on that fixture),
    /// keeping the palette/threshold floor at every offered
    /// rate. A
    /// 128-colour base palette was measured and rejected for the
    /// preset: it saved a further ~9–11% on UI clips but cost
    /// ~2 dB; it is used by [`MakeSmallerMode::Gentle`] instead,
    /// where the user has explicitly asked for a smaller copy.
    pub fn settings(&self) -> EncoderSettings {
        match self {
            Quality::Small => EncoderSettings {
                // Full resolution: gentle compression, not a
                // smaller picture. See the preset doc above.
                scale: 1.0,
                max_colors: 256,
                quant_step: 4,
                change_threshold: 6,
                perceptual_threshold: true,
                adaptive_palette: true,
                busy_max_colors: 128,
                busy_change_threshold: 10,
                busy_max_fps: 6,
                max_fps: 8,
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
    /// GIF/spool across the six benchmark clips; Balanced/Sharp
    /// unchanged since beta.5, Small recalibrated for the
    /// full-resolution beta.6 preset, whose ratio rises because
    /// the picture is no longer halved). This is a rough
    /// estimate for the while-recording size label, not a
    /// promise: the measured per-clip ratio spans orders of
    /// magnitude, because the lossless spool compresses flat UI
    /// far better than GIF does (the GIF can exceed the spool
    /// there), while lossy preset thinning/palette cuts busy
    /// content far below its spool. Capture frame rate moves it
    /// too: recording faster than the preset cap grows the spool
    /// without growing the GIF. Label it approximate in the UI,
    /// and prefer [`Quality::predicted_gif_bytes_range`] where
    /// the label has room for a range.
    pub fn predicted_gif_ratio(&self) -> f64 {
        match self {
            Quality::Small => 0.27,
            Quality::Balanced => 0.35,
            Quality::Sharp => 0.62,
        }
    }

    /// Predicted final GIF bytes from spool bytes so far, using
    /// [`Quality::predicted_gif_ratio`] (always below 1, so the
    /// point prediction never exceeds the spool size).
    pub fn predicted_gif_bytes(&self, spool_bytes: u64) -> u64 {
        (spool_bytes as f64 * self.predicted_gif_ratio()).round() as u64
    }

    /// Calibrated `(low, high)` predicted-ratio range bracketing
    /// [`Quality::predicted_gif_ratio`]. Content moves the
    /// spool-to-GIF ratio several-fold either way (flat UI
    /// finishes *above* its spool size; busy content far below
    /// it), so a point estimate alone misleads; the range is
    /// the full GIF/spool span measured across the six
    /// benchmark clips, rounded outward (Small 0.070–1.189,
    /// Balanced 0.089–2.005, Sharp 0.295–2.624). It is a rough
    /// bracket for the while-recording label (`~low–high`), not
    /// a bound: extreme content can finish outside it. The
    /// high end can exceed 1 (a finished GIF larger than the
    /// spool so far) on flat-UI content.
    pub fn predicted_gif_ratio_range(&self) -> (f64, f64) {
        match self {
            Quality::Small => (0.07, 1.20),
            Quality::Balanced => (0.08, 2.10),
            Quality::Sharp => (0.29, 2.70),
        }
    }

    /// `(low, high)` predicted final GIF bytes from spool bytes
    /// so far, using [`Quality::predicted_gif_ratio_range`].
    /// Zero spool predicts `(0, 0)`; the point estimate from
    /// [`Quality::predicted_gif_bytes`] always lies inside.
    pub fn predicted_gif_bytes_range(&self, spool_bytes: u64) -> (u64, u64) {
        let (low, high) = self.predicted_gif_ratio_range();
        (
            (spool_bytes as f64 * low).round() as u64,
            (spool_bytes as f64 * high).round() as u64,
        )
    }
}

/// An explicit "make a smaller copy" re-export, chosen by the
/// user on the result card after recording. Unlike the
/// [`Quality`] presets (chosen before recording), these are
/// applied to a finished take and always write a *copy* beside
/// the original, which is kept (the session layer owns the file
/// naming and the only-adopt-if-smaller rule). Both modes keep
/// a quality floor — no ghosting thresholds, no washed-out
/// palette — because a smaller copy that looks broken is worse
/// than the large original. The result of either mode is
/// labelled [`Quality::Small`] (see
/// [`MakeSmallerMode::quality_label`]): it is the bottom
/// quality step, and the copy's dimensions in the result say
/// honestly whether the picture itself was halved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakeSmallerMode {
    /// Same dimensions, same quality look, meaningfully smaller
    /// than Balanced/Sharp: 128-colour palette (base and busy),
    /// thresholds 6/10, frame-rate caps 8 fps / 5 busy (the
    /// busy cap scales down at low capture rates like Small's:
    /// 2.5 fps at a 5 fps capture, so the copy stays smaller
    /// than a Small original there too). The
    /// saving comes from palette and frame rate, never from
    /// ghosting thresholds (>6/10) or a palette under 128.
    /// Measured against Balanced: docs 1,031 vs 1,410 KiB
    /// (0.73x, 39.8 vs 42.2 dB), ui1080 2,565 vs 4,863 KiB
    /// (0.53x, 38.9 vs 41.9 dB), mixed1080 4,951 vs 7,359 KiB
    /// (0.67x, 34.3 vs 32.3 dB). Against a Small original it
    /// still saves roughly 9–15%, so the copy normally
    /// progresses; when it does not, the session layer discards
    /// it and keeps the current file.
    Gentle,
    /// Half the width and height, labelled as such by the
    /// caller (the result dimensions halve; the file name takes
    /// the `-half` suffix). Quality floor at the smaller size:
    /// thresholds 4/8, palette 256 base / 128 busy, and the
    /// Balanced frame-rate caps (15 fps / 12 busy) so the copy
    /// is much smaller, not merely smaller: measured against
    /// Balanced, docs 632 vs 1,410 KiB (0.45x), ui1080 2,049 vs
    /// 4,863 KiB (0.42x), mixed1080 2,385 vs 7,359 KiB (0.32x),
    /// at scaled PSNR 41.3/41.2/34.3 dB. Text will look softer
    /// at half size; that is the trade the user is choosing,
    /// and the caller must not offer it when the picture is
    /// already at half the recorded size.
    HalfDimensions,
}

impl MakeSmallerMode {
    /// Encoder settings for this mode.
    pub fn settings(&self) -> EncoderSettings {
        match self {
            MakeSmallerMode::Gentle => EncoderSettings {
                scale: 1.0,
                max_colors: 128,
                quant_step: 4,
                change_threshold: 6,
                perceptual_threshold: true,
                adaptive_palette: true,
                busy_max_colors: 128,
                busy_change_threshold: 10,
                busy_max_fps: 5,
                max_fps: 8,
            },
            MakeSmallerMode::HalfDimensions => EncoderSettings {
                scale: 0.5,
                max_colors: 256,
                quant_step: 4,
                change_threshold: 4,
                perceptual_threshold: true,
                adaptive_palette: true,
                busy_max_colors: 128,
                busy_change_threshold: 8,
                busy_max_fps: 12,
                max_fps: 15,
            },
        }
    }

    /// Output scale relative to the recorded region: 1.0 for
    /// [`MakeSmallerMode::Gentle`], 0.5 for
    /// [`MakeSmallerMode::HalfDimensions`].
    pub fn scale(&self) -> f64 {
        self.settings().scale
    }

    /// File-name suffix for the copy, inserted before the
    /// extension by the session layer (`name-smaller.gif`,
    /// `name-half.gif`), so the copy is recognisable beside the
    /// original it was made from.
    pub fn file_suffix(&self) -> &'static str {
        match self {
            MakeSmallerMode::Gentle => "-smaller",
            MakeSmallerMode::HalfDimensions => "-half",
        }
    }

    /// Quality label recorded on the copy's result: always
    /// [`Quality::Small`], the bottom quality step, for both
    /// modes. The label alone does not say whether dimensions
    /// were halved — the result's width/height against the
    /// recorded region do — so callers must not infer "already
    /// half size" from the label alone.
    pub fn quality_label(&self) -> Quality {
        Quality::Small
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
        // Every preset is full-resolution; Small must never use
        // a higher frame-rate cap or a lower change threshold
        // than Sharp. The one deliberate non-monotonic knob is
        // Small's busy palette (128, above Balanced's 64): the
        // quality floor forbids the washed-out 63-colour busy
        // palette, and Small's lower busy frame-rate cap —
        // scaled down proportionally at low capture rates, so
        // it still thins a 5 fps take — is what keeps its
        // files smaller despite it (pinned by the busy
        // size-ordering test below).
        let (s, b, sh) = (
            Quality::Small.settings(),
            Quality::Balanced.settings(),
            Quality::Sharp.settings(),
        );
        assert_eq!((s.scale, b.scale, sh.scale), (1.0, 1.0, 1.0));
        assert!(s.max_colors <= b.max_colors && b.max_colors <= sh.max_colors);
        assert!(s.quant_step >= b.quant_step && b.quant_step >= sh.quant_step);
        assert!(s.change_threshold >= b.change_threshold);
        assert!(b.change_threshold >= sh.change_threshold);
        assert!(b.busy_max_colors <= sh.busy_max_colors);
        assert!(s.busy_change_threshold <= b.busy_change_threshold);
        assert!(b.busy_change_threshold >= sh.busy_change_threshold);
        assert!(s.busy_max_fps <= b.busy_max_fps);
        assert!(b.busy_max_fps <= sh.busy_max_fps);
        assert!(s.max_fps <= b.max_fps && b.max_fps <= sh.max_fps);
        assert_eq!(Quality::default(), Quality::Balanced);
        assert_eq!(Quality::Small.scale(), s.scale);
        assert_eq!(Quality::Sharp.max_colors(), 256);
    }

    #[test]
    fn beta6_small_and_make_smaller_floors_are_pinned() {
        // Beta.6 Small is full-resolution gentle compression
        // with a quality floor (thresholds at most 6/10, palette
        // at least 128/128), and the make-smaller modes keep
        // the same floor. Pin the exact measured knobs so a
        // casual tweak has to re-run the benchmark instead of
        // drifting silently back to ghosting thresholds, a
        // washed palette, or a half-size Small.
        let (s, b, sh) = (
            Quality::Small.settings(),
            Quality::Balanced.settings(),
            Quality::Sharp.settings(),
        );
        assert_eq!((sh.change_threshold, sh.busy_change_threshold), (3, 3));
        assert_eq!((b.change_threshold, b.busy_change_threshold), (4, 14));
        assert_eq!(s.scale, 1.0);
        assert_eq!((s.max_colors, s.busy_max_colors), (256, 128));
        assert_eq!((s.change_threshold, s.busy_change_threshold), (6, 10));
        assert_eq!((s.max_fps, s.busy_max_fps), (8, 6));

        let gentle = MakeSmallerMode::Gentle.settings();
        assert_eq!(gentle.scale, 1.0);
        assert_eq!((gentle.max_colors, gentle.busy_max_colors), (128, 128));
        assert_eq!(
            (gentle.change_threshold, gentle.busy_change_threshold),
            (6, 10)
        );
        assert_eq!((gentle.max_fps, gentle.busy_max_fps), (8, 5));

        let half = MakeSmallerMode::HalfDimensions.settings();
        assert_eq!(half.scale, 0.5);
        assert_eq!((half.max_colors, half.busy_max_colors), (256, 128));
        assert_eq!((half.change_threshold, half.busy_change_threshold), (4, 8));
        assert_eq!((half.max_fps, half.busy_max_fps), (15, 12));

        // The floor itself, stated as bounds so the intent
        // survives any future retune within it.
        for settings in [s, gentle] {
            assert!(settings.change_threshold <= 6);
            assert!(settings.busy_change_threshold <= 10);
            assert!(settings.max_colors >= 128);
            assert!(settings.busy_max_colors >= 128);
        }
        assert!(half.change_threshold <= 4 && half.busy_change_threshold <= 8);
        assert_eq!(MakeSmallerMode::Gentle.file_suffix(), "-smaller");
        assert_eq!(MakeSmallerMode::HalfDimensions.file_suffix(), "-half");
        assert_eq!(MakeSmallerMode::Gentle.quality_label(), Quality::Small);
        assert_eq!(
            MakeSmallerMode::HalfDimensions.quality_label(),
            Quality::Small
        );
        assert_eq!(MakeSmallerMode::Gentle.scale(), 1.0);
        assert_eq!(MakeSmallerMode::HalfDimensions.scale(), 0.5);
    }

    #[test]
    fn predicted_gif_bytes_scales_with_preset() {
        // Calibrated ratios: monotonic in preset, linear in
        // spool bytes, and zero spool predicts zero. Small's
        // ratio rose with the full-resolution beta.6 preset
        // (it was 0.10 at half resolution).
        let spool = 10_000_000u64;
        assert_eq!(Quality::Small.predicted_gif_bytes(spool), 2_700_000);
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
    fn predicted_gif_range_brackets_point_estimate() {
        // The range is the honest label: it must bracket the
        // point estimate for every preset, stay ordered, and
        // predict (0, 0) for an empty spool. The high end may
        // exceed the spool size (flat UI finishes above its
        // spool); that is calibrated, not a bug.
        for quality in [Quality::Small, Quality::Balanced, Quality::Sharp] {
            assert_eq!(quality.predicted_gif_bytes_range(0), (0, 0));
            let spool = 10_000_000u64;
            let (low, high) = quality.predicted_gif_bytes_range(spool);
            let point = quality.predicted_gif_bytes(spool);
            assert!(
                low < point && point < high,
                "{quality:?}: {low} {point} {high}"
            );
            let (low_ratio, high_ratio) = quality.predicted_gif_ratio_range();
            assert!(low_ratio < quality.predicted_gif_ratio());
            assert!(quality.predicted_gif_ratio() < high_ratio);
        }
        // Ranges are ordered across presets at both ends.
        let (small_low, small_high) = Quality::Small.predicted_gif_bytes_range(10_000_000);
        let (balanced_low, balanced_high) = Quality::Balanced.predicted_gif_bytes_range(10_000_000);
        let (sharp_low, sharp_high) = Quality::Sharp.predicted_gif_bytes_range(10_000_000);
        assert!(small_low < balanced_low && balanced_low < sharp_low);
        assert!(small_high < balanced_high && balanced_high < sharp_high);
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
        // encoder tuning may move the sizes, but full-resolution
        // Small must stay under Balanced (its 6 fps busy cap
        // outweighs its larger 128-colour busy palette — at
        // 8 fps busy it measured larger than Balanced on
        // mixed1080), Gentle under Small, HalfDimensions well
        // under Balanced, and Balanced well under Sharp — an
        // ordering inversion or a lost busy/fps knob is the
        // regression this pins, not a few percent of drift.
        //
        // Run at delay 5 cs (20 fps) and delay 20 cs (5 fps, the
        // lowest offered capture rate): at 5 fps neither
        // Small's 6 fps busy cap nor Balanced's 12 fps cap
        // thins, so without the proportional busy-cap scaling
        // in `dirty_rect` Small's larger busy palette made it
        // larger than Balanced there (573,915 vs 459,511
        // bytes) even though it was smaller at 20 fps.
        for delay_cs in [5, 20] {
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
                        delay_cs,
                        bgra,
                    }
                })
                .collect();
            let size = |settings: EncoderSettings| {
                let mut enc = DirtyRectEncoder::with_settings(settings);
                let mut out = Vec::new();
                enc.encode(
                    frames.clone().into_iter(),
                    Quality::Balanced,
                    &mut out,
                    &mut |_| true,
                )
                .unwrap();
                out.len()
            };
            let (small, balanced, sharp) = (
                size(Quality::Small.settings()),
                size(Quality::Balanced.settings()),
                size(Quality::Sharp.settings()),
            );
            let gentle = size(MakeSmallerMode::Gentle.settings());
            let half = size(MakeSmallerMode::HalfDimensions.settings());
            assert!(
                small < balanced,
                "delay {delay_cs} cs: Small ({small}) should be smaller than Balanced ({balanced}) on busy content"
            );
            assert!(
                gentle < small,
                "delay {delay_cs} cs: Gentle ({gentle}) should be smaller than Small ({small}) on busy content"
            );
            assert!(
                half * 2 <= balanced,
                "delay {delay_cs} cs: HalfDimensions ({half}) should be at most half of Balanced ({balanced}) on busy content"
            );
            assert!(
                balanced * 4 <= sharp * 3,
                "delay {delay_cs} cs: Balanced ({balanced}) should be at most three quarters of Sharp ({sharp}) on busy content"
            );
        }
    }
}
