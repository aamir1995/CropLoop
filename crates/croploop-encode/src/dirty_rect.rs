//! The dirty-rect/UI encoder approved as CropLoop's sole automatic
//! encoder (decided 2026-12-30, Spike 4): one shared palette, zero
//! dithering, identical-frame coalescing, and sub-rectangle diff
//! frames with transparency for unchanged pixels inside the diff
//! box.
//!
//! Optimisation passes (docs/ENCODER.md): lossy colour
//! quantisation before palette building, a change threshold
//! against the *displayed* frame so near-identical pixels stay
//! transparent, a popularity/median-cut palette from a
//! full-resolution histogram, colour-table/LZW sizes fitted to
//! the content, preset frame-rate caps with delay-preserving
//! thinning, and content-adaptive ("busy") settings: video-like
//! content (very many distinct quantised colours) gets a smaller
//! palette, a perceptual change threshold and a lower frame-rate
//! cap, while UI-like content keeps the crisp base settings.

use std::io::Write;
use std::time::Instant;

use crate::gifwrite::{write_frame, write_header, write_trailer, GifFrame, LzwCompressor};
use crate::palette::{build_palette, Histogram, NearestColor, QuantGrid};
use crate::{EncodeError, EncodeFrame, EncodeStats, Encoder, EncoderSettings, Quality};
use croploop_core::MIN_DELAY_CS;

type PendingFrame = (Vec<u8>, u16, u16, u16, u16, u32, Option<u8>);
/// (width, height, BGRA, delay_cs) after preset scaling.
type ScaledFrame = (u32, u32, Vec<u8>, u32);

#[derive(Debug, Default, Clone, Copy)]
pub struct DirtyRectEncoder {
    /// Frames merged into the previous frame's delay because nothing
    /// (beyond the change threshold) changed.
    pub coalesced: u64,
    /// Frames dropped by the preset frame-rate cap, delay merged
    /// into the previous kept frame.
    pub thinned: u64,
    /// Settings override for tests / future advanced settings.
    /// `None` uses the `Quality` preset passed to `encode`.
    settings: Option<EncoderSettings>,
}

impl DirtyRectEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_settings(settings: EncoderSettings) -> Self {
        Self {
            settings: Some(settings),
            ..Self::default()
        }
    }
}

/// Box-average downscale of a BGRA frame. `scale` in (0, 1].
/// Takes the frame by value so the full-size path moves the buffer
/// instead of cloning it (a 1080p take is ~1.3 GB of BGRA;
/// cloning doubled peak memory for no change in output).
fn scale_bgra(frame: EncodeFrame, scale: f64) -> (u32, u32, Vec<u8>) {
    if scale >= 1.0 {
        return (frame.width, frame.height, frame.bgra);
    }
    let out_w = ((f64::from(frame.width) * scale).round() as u32).max(1);
    let out_h = ((f64::from(frame.height) * scale).round() as u32).max(1);
    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    for oy in 0..out_h {
        let y0 = oy * frame.height / out_h;
        let y1 = ((oy + 1) * frame.height / out_h).max(y0 + 1);
        for ox in 0..out_w {
            let x0 = ox * frame.width / out_w;
            let x1 = ((ox + 1) * frame.width / out_w).max(x0 + 1);
            let mut sum = [0u64; 4];
            let mut n = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = ((y * frame.width + x) * 4) as usize;
                    for c in 0..4 {
                        sum[c] += u64::from(frame.bgra[i + c]);
                    }
                    n += 1;
                }
            }
            let o = ((oy * out_w + ox) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
    (out_w, out_h, out)
}

/// Capture rate the busy frame-rate caps are calibrated at.
/// At or above it a busy cap applies as written; below it the
/// cap scales down in proportion (see
/// [`effective_busy_max_fps`]).
const BUSY_CAP_REFERENCE_FPS: f64 = 10.0;

/// Estimated capture rate from frame delays: the shortest delay
/// is the capture interval, because static holds only ever
/// lengthen a delay (coalesced frames merge into multiples of
/// the interval). The final frame is excluded — its delay is
/// the hold until Stop, which can be shorter than the interval.
/// `None` when there is no inter-frame delay to measure.
fn estimated_capture_fps(frames: &[ScaledFrame]) -> Option<f64> {
    let shortest = frames[..frames.len().saturating_sub(1)]
        .iter()
        .map(|frame| frame.3)
        .min()?;
    Some(100.0 / f64::from(shortest.max(1)))
}

/// Effective busy frame-rate cap for a take captured at
/// `capture_fps`. The busy caps are calibrated at capture rates
/// of [`BUSY_CAP_REFERENCE_FPS`] and above (the benchmark clips
/// and the default capture rate), where Small's 6 fps busy cap
/// keeps 60% of frames and Gentle's 5 fps keeps 50%. Below that
/// rate the cap scales down in the same proportion, floored at
/// half the written cap: at the lowest offered capture rate,
/// 5 fps, Small thins busy content to 3 fps and Gentle to
/// 2.5 fps. Without the scaling neither cap thins a 5 fps take
/// at all, and Small's 127-colour busy palette — kept for
/// readability where Balanced spends fidelity on 63 colours at
/// threshold 14 — makes its file *larger* than Balanced at
/// that rate (573,915 vs 459,511 bytes on the busy size-ordering
/// fixture); with it Small keeps the same 60% of frames it
/// keeps at 10 fps and stays smaller (355,361 bytes) without
/// crossing the palette/threshold quality floor. Caps of
/// 10 fps and above (Balanced/Half 12) scale to a rate still
/// above the capture rate, so they never thin a low-rate take
/// they would not have thinned before. The half-cap floor means
/// a sparse take (long holds, shortest delay far above the
/// capture interval) is never thinned below half the written
/// cap.
fn effective_busy_max_fps(busy_max_fps: u32, capture_fps: Option<f64>) -> f64 {
    let cap = f64::from(busy_max_fps);
    match capture_fps {
        Some(fps) if fps < BUSY_CAP_REFERENCE_FPS => {
            cap * (fps / BUSY_CAP_REFERENCE_FPS).clamp(0.5, 1.0)
        }
        _ => cap,
    }
}

/// Thin frames to at most `max_fps`, merging each dropped frame's
/// delay into the previous kept frame. Total duration is preserved
/// and the final frame is always kept, so the end state is shown.
/// Error diffusion on the keep deadline gives the right average
/// rate even when frame delays do not divide the interval (20 fps
/// to a 15 fps cap keeps 3 of every 4 frames, delays 5/5/10 cs).
/// The cap is fractional because the effective busy cap can be
/// (Gentle at a 5 fps capture rate thins to 2.5 fps); 0 means
/// no cap.
fn thin_frames(frames: Vec<ScaledFrame>, max_fps: f64) -> (Vec<ScaledFrame>, u64) {
    if max_fps <= 0.0 || frames.len() < 2 {
        return (frames, 0);
    }
    let interval_cs = 100.0 / max_fps;
    let mut kept: Vec<ScaledFrame> = Vec::with_capacity(frames.len());
    let mut thinned = 0u64;
    let mut t_cs = 0f64;
    let mut deadline = 0f64;
    let last = frames.len() - 1;
    for (i, frame) in frames.into_iter().enumerate() {
        let delay = frame.3;
        if i == 0 || i == last || t_cs >= deadline - interval_cs / 2.0 {
            kept.push(frame);
            deadline = (deadline + interval_cs).max(t_cs + interval_cs / 2.0);
            // After a long static gap the deadline must not lag so
            // far behind that a burst of frames all pass.
            if deadline < t_cs {
                deadline = t_cs + interval_cs;
            }
        } else {
            thinned += 1;
            if let Some(prev) = kept.last_mut() {
                prev.3 = prev.3.saturating_add(delay);
            }
        }
        t_cs += f64::from(delay);
    }
    (kept, thinned)
}

impl Encoder for DirtyRectEncoder {
    fn name(&self) -> &'static str {
        "dirty-rect"
    }

    fn encode<I, W>(
        &mut self,
        frames: I,
        quality: Quality,
        mut out: W,
        progress: &mut dyn FnMut(u64) -> bool,
    ) -> Result<EncodeStats, EncodeError>
    where
        I: Iterator<Item = EncodeFrame>,
        W: Write,
    {
        let started = Instant::now();
        let settings = self.settings.unwrap_or_else(|| quality.settings());
        let Some(grid) = QuantGrid::new(settings.quant_step) else {
            return Err(EncodeError::InvalidInput(format!(
                "quant_step {} not in {{2, 4, 8, 16}}",
                settings.quant_step
            )));
        };
        if !(settings.scale > 0.0 && settings.scale <= 1.0)
            || !(2..=256).contains(&settings.max_colors)
            || !(2..=256).contains(&settings.busy_max_colors)
        {
            return Err(EncodeError::InvalidInput(format!(
                "bad settings scale={} max_colors={} busy_max_colors={}",
                settings.scale, settings.max_colors, settings.busy_max_colors
            )));
        }
        let frames: Vec<EncodeFrame> = frames.collect();
        if frames.is_empty() {
            return Err(EncodeError::InvalidInput("no frames".into()));
        }
        let (width0, height0) = (frames[0].width, frames[0].height);
        if width0 == 0
            || height0 == 0
            || width0 > u32::from(u16::MAX)
            || height0 > u32::from(u16::MAX)
        {
            return Err(EncodeError::InvalidInput(format!(
                "bad dimensions {width0}x{height0}"
            )));
        }
        for f in &frames {
            if f.width != width0 || f.height != height0 {
                return Err(EncodeError::InvalidInput(
                    "frame dimensions change mid-take (resize is locked while recording)".into(),
                ));
            }
            if f.bgra.len() != (f.width * f.height * 4) as usize {
                return Err(EncodeError::InvalidInput("BGRA length mismatch".into()));
            }
        }

        let frames_in = frames.len() as u64;
        let scaled: Vec<ScaledFrame> = frames
            .into_iter()
            .map(|f| {
                let delay = f.delay_cs.max(MIN_DELAY_CS);
                let (w, h, bgra) = scale_bgra(f, settings.scale);
                (w, h, bgra, delay)
            })
            .collect();
        let (width, height) = (scaled[0].0, scaled[0].1);
        self.coalesced = 0;

        // Shared palette from a full-resolution histogram of up to
        // 16 evenly spaced frames, plus the final frame when the
        // stride would skip it, so a colour introduced only at
        // the end is represented. (Respreading the 16 samples to
        // end exactly on the final frame was tried and rejected:
        // the new stride aliases with periodic content and can
        // drop a recurring colour from the palette.) Full
        // resolution matters: stride sampling steps over thin
        // text strokes at 1080p. The histogram is taken before
        // frame-rate thinning so the busy decision below can also
        // choose the thinning rate; sampling frames that will be
        // thinned only widens the palette's colour coverage.
        let sample_count = scaled.len().min(16);
        let mut hist = Histogram::new(grid);
        for i in 0..sample_count {
            hist.add_bgra(&scaled[i * scaled.len() / sample_count].2);
        }
        if scaled.len() > sample_count {
            hist.add_bgra(&scaled[scaled.len() - 1].2);
        }
        let pre_thinning_entries = hist.entries();
        // Busy (video-like) content has tens of thousands of
        // distinct quantised colours; UI content a few thousand
        // (benchmark: motion/mixed/smooth ~90-105k, ui/docs <6k).
        // Busy content switches to the busy knobs: smaller palette,
        // perceptual change threshold, lower frame-rate cap.
        let busy = settings.adaptive_palette && pre_thinning_entries.len() > 16_384;
        let (max_colors, threshold, perceptual, max_fps) = if busy {
            (
                settings.busy_max_colors,
                settings.busy_change_threshold,
                true,
                effective_busy_max_fps(settings.busy_max_fps, estimated_capture_fps(&scaled)),
            )
        } else {
            (
                settings.max_colors,
                settings.change_threshold,
                settings.perceptual_threshold,
                f64::from(settings.max_fps),
            )
        };
        let (scaled, thinned) = thin_frames(scaled, max_fps);
        self.thinned = thinned;
        // Palette coverage for retained frames: the pre-thinning
        // samples above decide "busy", but thinning can retain a
        // frame those samples skipped (its colour would map to
        // the nearest sampled colour and could vanish). Add
        // kept-frame samples to the same histogram — all of them
        // when 16 or fewer are kept, else 16 evenly spaced plus
        // the final kept frame — without respreading the
        // existing sample indices.
        let kept_samples = scaled.len().min(16);
        for i in 0..kept_samples {
            hist.add_bgra(&scaled[i * scaled.len() / kept_samples].2);
        }
        if scaled.len() > kept_samples {
            hist.add_bgra(&scaled[scaled.len() - 1].2);
        }
        let entries = hist.entries();
        // One index is reserved for transparency.
        let max_palette = (max_colors - 1) as usize;
        let palette = build_palette(&entries, max_palette, grid);
        drop(hist);
        let transparent = palette.len() as u8;
        let palette_colors = palette.clone();
        let mut mapper = NearestColor::new(palette, grid);

        // Encode into memory, then write out on success: a cancel
        // mid-encode leaves nothing behind for any caller, not just
        // the session layer's temp-file rename.
        let mut gif: Vec<u8> = Vec::new();
        // Header palette includes a slot for the transparent index
        // so the table size / minimum code size cover it.
        let mut header_palette: Vec<[u8; 3]> = mapper.palette().to_vec();
        header_palette.push([0, 0, 0]);
        let min_code_size = write_header(&mut gif, width as u16, height as u16, &header_palette)?;
        drop(header_palette);

        let w = width as usize;
        let npix = w * height as usize;
        let threshold = i32::from(threshold);
        let mut displayed: Vec<u8> = vec![0; npix];
        let mut frame_idx: Vec<u8> = vec![0; npix];
        let mut redraw: Vec<u8> = vec![0; npix];
        let mut pending: Option<PendingFrame> = None;
        let mut frames_written = 0u64;
        let mut lzw = LzwCompressor::new();

        let flush_pending = |gif: &mut Vec<u8>,
                             pending: &mut Option<PendingFrame>,
                             frames_written: &mut u64,
                             lzw: &mut LzwCompressor|
         -> Result<(), EncodeError> {
            if let Some((indices, x, y, fw, fh, delay, transp)) = pending.take() {
                write_frame(
                    gif,
                    &GifFrame {
                        indices: &indices,
                        x,
                        y,
                        width: fw,
                        height: fh,
                        delay_cs: delay,
                        transparent_index: transp,
                        min_code_size,
                    },
                    lzw,
                )?;
                *frames_written += 1;
            }
            Ok(())
        };

        for (n, (_, _, bgra, delay)) in scaled.into_iter().enumerate() {
            if n == 0 {
                for (i, px) in bgra.as_chunks::<4>().0.iter().enumerate() {
                    let (idx, _) = mapper.map([px[2], px[1], px[0]]);
                    frame_idx[i] = idx;
                }
                displayed.copy_from_slice(&frame_idx);
                pending = Some((
                    frame_idx.clone(),
                    0,
                    0,
                    width as u16,
                    height as u16,
                    delay,
                    None,
                ));
            } else {
                // Index and decide redraw in one pass. A pixel is
                // redrawn only if its new palette index differs
                // from the displayed one *and* its quantised colour
                // differs from the displayed colour by more than
                // the threshold. Suppressed pixels keep the old
                // displayed index, so error stays bounded.
                let palette = &palette_colors;
                let mut any = false;
                let (mut x0, mut y0) = (usize::MAX, usize::MAX);
                let (mut x1, mut y1) = (0usize, 0usize);
                for (i, px) in bgra.as_chunks::<4>().0.iter().enumerate() {
                    let (idx, quantized) = mapper.map([px[2], px[1], px[0]]);
                    frame_idx[i] = idx;
                    let shown = displayed[i];
                    let redraw_px = idx != shown && {
                        let shown_rgb = palette[shown as usize];
                        if perceptual {
                            // Luma-weighted RMS difference (weights
                            // 3/4/2, as in nearest-colour mapping):
                            // blue-only drift is tolerated, green /
                            // luma changes redraw. Compared against
                            // the displayed colour, so the weighted
                            // error stays bounded by the threshold
                            // plus palette error.
                            let d = [0, 1, 2]
                                .map(|c| i32::from(quantized[c]) - i32::from(shown_rgb[c]));
                            3 * d[0] * d[0] + 4 * d[1] * d[1] + 2 * d[2] * d[2]
                                > 9 * threshold * threshold
                        } else {
                            (0..3).any(|c| {
                                (i32::from(quantized[c]) - i32::from(shown_rgb[c])).abs()
                                    > threshold
                            })
                        }
                    };
                    redraw[i] = u8::from(redraw_px);
                    if redraw_px {
                        displayed[i] = idx;
                        any = true;
                        let (x, y) = (i % w, i / w);
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
                if !any {
                    // Nothing visibly changed: coalesce the delay.
                    if let Some(pend) = &mut pending {
                        pend.5 = pend.5.saturating_add(delay);
                    }
                    self.coalesced += 1;
                } else {
                    flush_pending(&mut gif, &mut pending, &mut frames_written, &mut lzw)?;
                    let (cw, ch) = (x1 - x0, y1 - y0);
                    let mut crop = Vec::with_capacity(cw * ch);
                    for y in y0..y1 {
                        let row = y * w;
                        for x in x0..x1 {
                            let i = row + x;
                            crop.push(if redraw[i] != 0 {
                                frame_idx[i]
                            } else {
                                transparent
                            });
                        }
                    }
                    pending = Some((
                        crop,
                        x0 as u16,
                        y0 as u16,
                        cw as u16,
                        ch as u16,
                        delay,
                        Some(transparent),
                    ));
                }
            }
            if !progress(n as u64 + 1) {
                return Err(EncodeError::Cancelled);
            }
        }
        flush_pending(&mut gif, &mut pending, &mut frames_written, &mut lzw)?;
        write_trailer(&mut gif)?;

        out.write_all(&gif)?;
        out.flush()?;
        Ok(EncodeStats {
            frames_in,
            frames_written,
            bytes_written: gif.len() as u64,
            elapsed: started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, rgb: [u8; 3], delay_cs: u32) -> EncodeFrame {
        let mut bgra = Vec::new();
        for _ in 0..width * height {
            bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        EncodeFrame {
            width,
            height,
            delay_cs,
            bgra,
        }
    }

    fn encode(
        frames: Vec<EncodeFrame>,
        quality: Quality,
    ) -> (Vec<u8>, EncodeStats, DirtyRectEncoder) {
        let mut enc = DirtyRectEncoder::new();
        let mut out = Vec::new();
        let stats = enc
            .encode(frames.into_iter(), quality, &mut out, &mut |_| true)
            .unwrap();
        (out, stats, enc)
    }

    #[test]
    fn coalesces_identical_frames() {
        let frames = vec![
            solid(16, 16, [255, 0, 0], 10),
            solid(16, 16, [255, 0, 0], 10),
            solid(16, 16, [0, 0, 255], 10),
        ];
        let (out, stats, enc) = encode(frames, Quality::Balanced);
        assert_eq!(stats.frames_in, 3);
        assert_eq!(stats.frames_written, 2);
        assert_eq!(enc.coalesced, 1);
        assert_eq!(&out[0..6], b"GIF89a");
        assert_eq!(stats.bytes_written, out.len() as u64);
    }

    #[test]
    fn palette_sampling_includes_final_frame() {
        // More than the 16 sampled frames, with white introduced
        // only by the final frame: palette sampling must include
        // that frame or white maps to the dark colour and the
        // final frame coalesces away.
        let mut frames: Vec<EncodeFrame> =
            (0..16).map(|_| solid(16, 16, [16, 16, 16], 5)).collect();
        frames.push(solid(16, 16, [255, 255, 255], 5));
        let (out, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, 2, "final white frame is written");
        // Global colour table starts at byte 13; its size is
        // 2^(n+1) entries, n in the packed field's low 3 bits.
        let gct_entries = 1usize << ((out[10] & 0x07) + 1);
        let gct = &out[13..13 + gct_entries * 3];
        assert!(
            gct.as_chunks::<3>()
                .0
                .iter()
                .any(|rgb| rgb.iter().all(|&c| c >= 240)),
            "palette retains the final frame's white: {gct:?}"
        );
    }

    #[test]
    fn palette_sampling_covers_retained_frames() {
        // 18 frames at 5 cs, Balanced: pre-thinning palette
        // samples skip frame 8, but thinning retains it (14
        // frames kept). If kept-frame samples are not added to
        // the histogram, frame 8's white maps to dark grey and
        // the retained white frame vanishes.
        let frames: Vec<EncodeFrame> = (0..18)
            .map(|i| {
                let level = if i == 8 {
                    255
                } else if i % 2 == 0 {
                    16
                } else {
                    32
                };
                solid(16, 16, [level, level, level], 5)
            })
            .collect();
        let (out, stats, _) = encode(frames, Quality::Balanced);
        assert!(stats.frames_written >= 3, "white frame is written");
        let gct_entries = 1usize << ((out[10] & 0x07) + 1);
        let gct = &out[13..13 + gct_entries * 3];
        assert!(
            gct.as_chunks::<3>()
                .0
                .iter()
                .any(|rgb| rgb.iter().all(|&c| c >= 240)),
            "palette retains the retained frame's white: {gct:?}"
        );
    }

    #[test]
    fn small_preset_keeps_full_resolution() {
        // Beta.6: Small is full-resolution gentle compression;
        // halving the picture is only the explicit
        // HalfDimensions make-smaller copy.
        let (out, _, _) = encode(vec![solid(1920, 1080, [10, 20, 30], 10)], Quality::Small);
        // Logical screen width/height at bytes 6..10, little-endian.
        assert_eq!(u16::from_le_bytes([out[6], out[7]]), 1920);
        assert_eq!(u16::from_le_bytes([out[8], out[9]]), 1080);

        let mut enc =
            DirtyRectEncoder::with_settings(crate::MakeSmallerMode::HalfDimensions.settings());
        let mut half = Vec::new();
        enc.encode(
            vec![solid(1920, 1080, [10, 20, 30], 10)].into_iter(),
            Quality::Small,
            &mut half,
            &mut |_| true,
        )
        .unwrap();
        assert_eq!(u16::from_le_bytes([half[6], half[7]]), 960);
        assert_eq!(u16::from_le_bytes([half[8], half[9]]), 540);
    }

    #[test]
    fn change_threshold_suppresses_near_identical_frames() {
        // A 4-level shift is within Balanced's threshold (4): the
        // frame coalesces. A 60-level shift redraws.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [104, 102, 100], 5),
            solid(32, 32, [160, 100, 100], 5),
        ];
        let (_, stats, enc) = encode(frames, Quality::Balanced);
        assert_eq!(stats.frames_written, 2);
        assert_eq!(enc.coalesced, 1);

        // A 4-level R/G shift is within Balanced's max-channel
        // threshold (4), so Balanced coalesces; Sharp's
        // perceptual threshold (3) is below the shift's weighted
        // RMS (~4.4), so Sharp redraws it.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [106, 104, 100], 5),
        ];
        let (_, stats, _) = encode(frames.clone(), Quality::Balanced);
        assert_eq!(stats.frames_written, 1);
        let (_, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, 2);

        // A blue-only shift of 12 levels is within Small's
        // perceptual threshold (weighted RMS ~5.7 <= 6), where a
        // max-channel threshold of 6 would redraw; Sharp still
        // redraws it.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [100, 100, 112], 5),
        ];
        let (_, stats, _) = encode(frames.clone(), Quality::Small);
        assert_eq!(stats.frames_written, 1);
        let (_, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, 2);
    }

    #[test]
    fn threshold_error_does_not_accumulate() {
        // Slow drift of 3 levels/frame: each step is within the
        // threshold of the previous *source* frame, but compared
        // against the displayed colour it must eventually redraw
        // instead of drifting forever.
        let frames: Vec<EncodeFrame> = (0..20)
            .map(|i| solid(16, 16, [100 + i * 3, 100, 100], 5))
            .collect();
        let (_, stats, _) = encode(frames, Quality::Balanced);
        assert!(
            stats.frames_written > 2,
            "drift must redraw, wrote {}",
            stats.frames_written
        );
        assert!(stats.frames_written < 20, "but not every frame");
    }

    #[test]
    fn frame_rate_cap_thins_and_preserves_duration() {
        // 41 frames at 20 fps (5 cs), every frame distinct.
        let frames: Vec<EncodeFrame> = (0..41)
            .map(|i| {
                solid(
                    16,
                    16,
                    [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]][i % 4],
                    5,
                )
            })
            .collect();
        let (_, stats, enc) = encode(frames, Quality::Balanced);
        // 15 fps cap over 2.05 s: about 31 frames kept.
        assert_eq!(enc.thinned, 10, "thinned {}", enc.thinned);
        assert_eq!(stats.frames_written, 31);

        // Sharp (30 fps cap) keeps all 20 fps frames.
        let frames: Vec<EncodeFrame> = (0..41)
            .map(|i| {
                solid(
                    16,
                    16,
                    [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]][i % 4],
                    5,
                )
            })
            .collect();
        let (_, stats, enc) = encode(frames, Quality::Sharp);
        assert_eq!(enc.thinned, 0);
        assert_eq!(stats.frames_written, 41);
    }

    #[test]
    fn adaptive_table_size_for_flat_content() {
        // Two colours + transparent = 3 entries -> 4-entry table.
        let frames = vec![
            solid(32, 32, [255, 255, 255], 10),
            solid(32, 32, [0, 0, 0], 10),
        ];
        let (out, _, _) = encode(frames, Quality::Balanced);
        assert_eq!(out[10], 0xf1, "packed field: 4-entry GCT");
    }

    #[test]
    fn adaptive_palette_caps_busy_content() {
        // Video-like frame: tens of thousands of distinct colours.
        let mut bgra = Vec::new();
        for i in 0..256u32 * 256 {
            let h = i.wrapping_mul(2_654_435_761);
            let r = (h >> 24) as u8;
            let g = (h >> 16) as u8;
            let b = (h >> 8) as u8;
            bgra.extend_from_slice(&[b, g, r, 255]);
        }
        let frame = EncodeFrame {
            width: 256,
            height: 256,
            delay_cs: 10,
            bgra,
        };
        // Balanced busy settings cap the table at 64 entries
        // (packed 0xf5); Sharp keeps 256 (0xf7).
        let (out, _, _) = encode(vec![frame.clone()], Quality::Balanced);
        assert_eq!(out[10], 0xf5, "Balanced busy-content table");
        let (out, _, _) = encode(vec![frame], Quality::Sharp);
        assert_eq!(out[10], 0xf7, "Sharp table");
    }

    #[test]
    fn busy_content_uses_lower_frame_rate_cap() {
        // 41 noise frames at 20 fps: busy content, so Balanced
        // thins to its 12 fps busy cap (more than the 10 frames
        // the 15 fps base cap would thin), Sharp keeps all.
        let noise = |seed: u32| {
            let mut bgra = Vec::new();
            for i in 0..256u32 * 256 {
                let h = (i ^ seed.wrapping_mul(0x9e37_79b9)).wrapping_mul(2_654_435_761);
                bgra.extend_from_slice(&[(h >> 8) as u8, (h >> 16) as u8, (h >> 24) as u8, 255]);
            }
            EncodeFrame {
                width: 256,
                height: 256,
                delay_cs: 5,
                bgra,
            }
        };
        let frames: Vec<EncodeFrame> = (0..41).map(noise).collect();
        let (_, stats, enc) = encode(frames.clone(), Quality::Balanced);
        assert!(enc.thinned > 10, "busy cap thinned {}", enc.thinned);
        assert!(stats.frames_written < 31);
        let (_, stats, enc) = encode(frames, Quality::Sharp);
        assert_eq!(enc.thinned, 0);
        assert_eq!(stats.frames_written, 41);
    }

    #[test]
    fn busy_cap_scales_down_below_reference_capture_rate() {
        // At/above the 10 fps reference rate the written busy
        // cap applies unchanged (benchmark behaviour); below it
        // the cap scales in proportion, floored at half, so a
        // 5 fps capture thins Small busy content to 3 fps and
        // Gentle to 2.5 fps instead of not thinning at all.
        assert_eq!(effective_busy_max_fps(6, Some(20.0)), 6.0);
        assert_eq!(effective_busy_max_fps(6, Some(10.0)), 6.0);
        assert_eq!(effective_busy_max_fps(6, Some(5.0)), 3.0);
        assert_eq!(effective_busy_max_fps(5, Some(5.0)), 2.5);
        // Balanced/Half's 12 fps busy cap scales to 6 fps at a
        // 5 fps capture — still above the capture rate, so a
        // low-rate take is not thinned.
        assert_eq!(effective_busy_max_fps(12, Some(5.0)), 6.0);
        // The half-cap floor: a sparse take whose shortest
        // delay implies a very low rate is never thinned below
        // half the written cap, and an unmeasurable rate (or a
        // zero cap) leaves the cap as written.
        assert_eq!(effective_busy_max_fps(6, Some(1.0)), 3.0);
        assert_eq!(effective_busy_max_fps(6, None), 6.0);
        assert_eq!(effective_busy_max_fps(0, Some(5.0)), 0.0);
    }

    #[test]
    fn capture_rate_estimate_ignores_holds_and_final_frame() {
        let frame = |delay_cs: u32| (16, 16, Vec::new(), delay_cs);
        // Uniform 5 fps.
        assert_eq!(
            estimated_capture_fps(&[frame(20), frame(20), frame(20)]),
            Some(5.0)
        );
        // 10 fps capture with a static hold (30 cs) and a short
        // hold until Stop on the final frame (2 cs): the
        // shortest inter-frame delay is the capture interval.
        assert_eq!(
            estimated_capture_fps(&[frame(10), frame(30), frame(10), frame(2)]),
            Some(10.0)
        );
        // No inter-frame delay to measure.
        assert_eq!(estimated_capture_fps(&[frame(20)]), None);
        assert_eq!(estimated_capture_fps(&[]), None);
    }

    #[test]
    fn custom_settings_are_validated() {
        let mut enc = DirtyRectEncoder::with_settings(EncoderSettings {
            scale: 1.0,
            max_colors: 128,
            quant_step: 3,
            change_threshold: 8,
            perceptual_threshold: false,
            adaptive_palette: true,
            busy_max_colors: 64,
            busy_change_threshold: 18,
            busy_max_fps: 12,
            max_fps: 15,
        });
        let err = enc
            .encode(
                vec![solid(8, 8, [0, 0, 0], 10)].into_iter(),
                Quality::Balanced,
                Vec::new(),
                &mut |_| true,
            )
            .unwrap_err();
        assert!(matches!(err, EncodeError::InvalidInput(_)));
    }

    #[test]
    fn cancellation_and_invalid_input() {
        let frames = vec![solid(8, 8, [0, 0, 0], 10), solid(8, 8, [9, 9, 9], 10)];
        let mut enc = DirtyRectEncoder::new();
        let mut out = Vec::new();
        let err = enc
            .encode(frames.into_iter(), Quality::Balanced, &mut out, &mut |_| {
                false
            })
            .unwrap_err();
        assert!(matches!(err, EncodeError::Cancelled));
        assert!(out.is_empty(), "cancel writes nothing");

        let mut enc = DirtyRectEncoder::new();
        let err = enc
            .encode(
                Vec::new().into_iter(),
                Quality::Balanced,
                Vec::new(),
                &mut |_| true,
            )
            .unwrap_err();
        assert!(matches!(err, EncodeError::InvalidInput(_)));
    }
    /// Minimal GIF reader for regression tests: composites every
    /// image frame (honouring the transparent index, disposal 1)
    /// and returns the displayed canvas after each frame.
    fn decode_composited(gif: &[u8]) -> Vec<Vec<[u8; 3]>> {
        assert_eq!(&gif[0..6], b"GIF89a");
        let width = usize::from(u16::from_le_bytes([gif[6], gif[7]]));
        let height = usize::from(u16::from_le_bytes([gif[8], gif[9]]));
        let gct_entries = 1usize << ((gif[10] & 0x07) + 1);
        let palette: Vec<[u8; 3]> = gif[13..13 + gct_entries * 3].as_chunks::<3>().0.to_vec();
        let mut pos = 13 + gct_entries * 3;
        let mut canvas = vec![[0u8; 3]; width * height];
        let mut frames = Vec::new();
        let mut transparent: Option<u8> = None;
        let read_sub_blocks = |gif: &[u8], pos: &mut usize| -> Vec<u8> {
            let mut data = Vec::new();
            loop {
                let len = usize::from(gif[*pos]);
                *pos += 1;
                if len == 0 {
                    break;
                }
                data.extend_from_slice(&gif[*pos..*pos + len]);
                *pos += len;
            }
            data
        };
        while pos < gif.len() {
            match gif[pos] {
                0x3b => break,
                0x21 => {
                    let label = gif[pos + 1];
                    pos += 2;
                    if label == 0xf9 {
                        // Graphic control: size, packed, delay,
                        // transparent index, terminator.
                        let packed = gif[pos + 1];
                        // The compositor below only implements
                        // disposal 1 (do not dispose), which is
                        // what the writer emits; anything else
                        // would make the decoded canvas wrong
                        // rather than merely different, so pin
                        // it instead of silently compositing
                        // under the wrong rule.
                        assert_eq!(
                            (packed >> 2) & 0b111,
                            1,
                            "disposal method must be 1 (do not dispose)"
                        );
                        transparent = (packed & 1 != 0).then_some(gif[pos + 4]);
                        pos += 6;
                    } else {
                        // Application / comment / plain-text:
                        // fixed-size block, then sub-blocks.
                        let len = usize::from(gif[pos]);
                        pos += 1 + len;
                        read_sub_blocks(gif, &mut pos);
                    }
                }
                0x2c => {
                    let x = usize::from(u16::from_le_bytes([gif[pos + 1], gif[pos + 2]]));
                    let y = usize::from(u16::from_le_bytes([gif[pos + 3], gif[pos + 4]]));
                    let fw = usize::from(u16::from_le_bytes([gif[pos + 5], gif[pos + 6]]));
                    let fh = usize::from(u16::from_le_bytes([gif[pos + 7], gif[pos + 8]]));
                    assert_eq!(gif[pos + 9] & 0x80, 0, "no local colour table expected");
                    let min_code = gif[pos + 10];
                    pos += 11;
                    let data = read_sub_blocks(gif, &mut pos);
                    let indices = lzw_decode(min_code, &data, fw * fh);
                    for (i, &idx) in indices.iter().enumerate() {
                        if Some(idx) != transparent {
                            canvas[(y + i / fw) * width + x + i % fw] = palette[idx as usize];
                        }
                    }
                    frames.push(canvas.clone());
                }
                other => panic!("unexpected GIF block {other:#04x} at {pos}"),
            }
        }
        frames
    }

    /// Reference LZW decoder (dictionary lags the encoder's by
    /// one entry, so codes widen one entry earlier).
    fn lzw_decode(min_code: u8, data: &[u8], expected: usize) -> Vec<u8> {
        let clear = 1u32 << min_code;
        let eoi = clear + 1;
        let mut prefix = vec![0u32; 4096];
        let mut suffix = vec![0u8; 4096];
        let mut out = Vec::with_capacity(expected);
        let mut bitpos = 0usize;
        let mut read_code = |size: u32| -> Option<u32> {
            let mut val = 0u32;
            for i in 0..size {
                let p = bitpos + i as usize;
                if p / 8 >= data.len() {
                    return None;
                }
                val |= u32::from((data[p / 8] >> (p % 8)) & 1) << i;
            }
            bitpos += size as usize;
            Some(val)
        };
        let mut code_size = u32::from(min_code) + 1;
        let mut next = eoi + 1;
        let mut prev: Option<u32> = None;
        let mut stack: Vec<u8> = Vec::new();
        while let Some(code) = read_code(code_size) {
            if code == clear {
                code_size = u32::from(min_code) + 1;
                next = eoi + 1;
                prev = None;
                continue;
            }
            if code == eoi {
                break;
            }
            let first;
            if code < next {
                let mut c = code;
                while c >= clear {
                    stack.push(suffix[c as usize]);
                    c = prefix[c as usize];
                }
                first = c as u8;
                stack.push(first);
                stack.reverse();
            } else if let Some(p) = prev {
                let mut c = p;
                while c >= clear {
                    stack.push(suffix[c as usize]);
                    c = prefix[c as usize];
                }
                first = c as u8;
                stack.push(first);
                stack.reverse();
                stack.push(first);
            } else {
                break;
            }
            out.extend_from_slice(&stack);
            stack.clear();
            if let Some(p) = prev {
                if next < 4096 {
                    prefix[next as usize] = p;
                    suffix[next as usize] = first;
                    next += 1;
                    if next == (1 << code_size) && code_size < 12 {
                        code_size += 1;
                    }
                }
            }
            prev = Some(code);
            if out.len() >= expected {
                break;
            }
        }
        out.truncate(expected);
        out
    }

    #[test]
    fn sharp_moving_content_leaves_no_stale_pixels() {
        // Regression (beta.4 hardware test): shading/ghosting in
        // every preset. A low-contrast block (4 levels above the
        // background, inside the old Sharp change threshold)
        // moves across a flat field while a high-contrast marker
        // keeps every frame written. Threshold suppression used
        // to leave the block's trail behind as stale pixels;
        // Sharp must redraw every changed pixel, so each decoded
        // frame matches the quantised source exactly.
        let (w, h) = (64u32, 32u32);
        let bg = [102u8, 102, 102];
        let block = [106u8, 106, 106];
        let marker = [254u8, 2, 2];
        let mut sources: Vec<Vec<[u8; 3]>> = Vec::new();
        let mut frames = Vec::new();
        for n in 0..12u32 {
            let mut px = vec![bg; (w * h) as usize];
            let bx = 2 + n * 4;
            for y in 8..24 {
                for x in bx..bx + 16 {
                    px[(y * w + x) as usize] = block;
                }
            }
            let mx = 60 - n * 4;
            for y in 2..6 {
                for x in mx..mx + 4 {
                    px[(y * w + x) as usize] = marker;
                }
            }
            sources.push(px.clone());
            let mut bgra = Vec::new();
            for rgb in &px {
                bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            }
            frames.push(EncodeFrame {
                width: w,
                height: h,
                delay_cs: 4,
                bgra,
            });
        }
        let (out, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, sources.len() as u64);
        let grid = QuantGrid::new(Quality::Sharp.settings().quant_step).unwrap();
        let decoded = decode_composited(&out);
        assert_eq!(decoded.len(), sources.len());
        for (n, (shown, source)) in decoded.iter().zip(&sources).enumerate() {
            for (i, (&shown_px, &source_px)) in shown.iter().zip(source).enumerate() {
                assert_eq!(
                    shown_px,
                    grid.quantize(source_px),
                    "frame {n} pixel {i} (x={}, y={}) is stale",
                    i % w as usize,
                    i / w as usize
                );
            }
        }
    }

    #[test]
    fn small_preset_keeps_colour_rich_ui_text_readable() {
        // Regression (beta.4/beta.5 hardware tests): Small was
        // unusable on UI/text content when it halved the
        // picture and merged colours into a small palette.
        // Beta.6 Small is full-resolution with a 255-colour
        // base palette and a threshold of 6; pin the decoded
        // result, not just the constants: ink pixels must
        // survive Small encoding close to their source colour
        // at the recorded size, and a subtle selection/hover
        // brightening must actually be redrawn rather than
        // suppressed as ghosting. The colour count is amplified
        // for a tiny fixture (96 ink colours, where a real UI
        // clip has hundreds to thousands of distinct colours),
        // so a palette cut back to 63 colours is decisive at
        // 320x200 instead of needing a full-size benchmark clip.
        const W: usize = 320; // Small keeps the recorded width
        const H: usize = 200; // Small keeps the recorded height
        const ROWS: usize = 12;
        const WORDS_PER_ROW: usize = 8;
        const SELECTED_ROW: usize = 5;

        // 96 deterministic ink colours on a coarse RGB grid
        // (spacing 40-56 per channel), all on the quantisation
        // grid so palette merging, not quantisation, is what
        // the assertions measure.
        let accent = |idx: usize| -> [u8; 3] {
            [
                [18, 74, 130, 186][idx % 4],
                [18, 74, 130, 186][(idx / 4) % 4],
                [18, 58, 98, 138, 178, 218][idx / 16],
            ]
        };
        let ink_colours: std::collections::HashSet<[u8; 3]> =
            (0..ROWS * WORDS_PER_ROW).map(accent).collect();
        assert_eq!(ink_colours.len(), 96);

        fn fill(px: &mut [[u8; 3]], x: usize, y: usize, w: usize, h: usize, colour: [u8; 3]) {
            for row in y..y + h {
                for col in x..x + w {
                    px[row * W + col] = colour;
                }
            }
        }

        // One editor/dashboard-like scene at output resolution;
        // `selection` is the selected row's background, which
        // brightens by 16 levels between the two frames (well
        // above Small's threshold of 6, so a threshold raised
        // back to the ghosting beta.3 value of 16 leaves it
        // stale).
        let scene = |selection: [u8; 3]| -> Vec<[u8; 3]> {
            let mut px = vec![[242, 242, 242]; W * H];
            // Header bar with title text bars.
            fill(&mut px, 0, 0, W, 24, [30, 34, 42]);
            for i in 0..6 {
                fill(&mut px, 12 + i * 18, 9, 12, 6, [254, 254, 254]);
            }
            // Sidebar with menu rows.
            fill(&mut px, 0, 24, 56, H - 24, [226, 230, 234]);
            for i in 0..9 {
                let y = 36 + i * 16;
                fill(&mut px, 8, y, 8, 8, accent(i * 11 % 96));
                let bar = if i == 2 {
                    [58, 98, 178]
                } else if i % 2 == 0 {
                    [102, 106, 114]
                } else {
                    [162, 166, 174]
                };
                fill(&mut px, 22, y + 1, 26 - (i % 3) * 5, 6, bar);
            }
            // Text rows: each word is glyph-like strokes plus an
            // underline in its own ink colour.
            for row in 0..ROWS {
                let y = 32 + row * 13;
                let bg = if row == SELECTED_ROW {
                    selection
                } else if row % 2 == 0 {
                    [254, 254, 254]
                } else {
                    [234, 238, 242]
                };
                fill(&mut px, 64, y, 248, 13, bg);
                for slot in 0..WORDS_PER_ROW {
                    let idx = row * WORDS_PER_ROW + slot;
                    let colour = accent(idx);
                    let x = 68 + slot * 30;
                    let hash = (idx as u32).wrapping_mul(2_654_435_761);
                    for cell in 0..6 {
                        if cell == 0 || cell == 3 || (hash >> cell) & 1 == 1 {
                            fill(&mut px, x + cell * 4, y + 3, 3, 7, colour);
                        }
                        if (hash >> (8 + cell)) & 1 == 1 {
                            fill(&mut px, x + cell * 4, y + 3, 4, 2, colour);
                        }
                    }
                    fill(
                        &mut px,
                        x,
                        y + 11,
                        12 + (hash >> 16) as usize % 12,
                        2,
                        colour,
                    );
                }
            }
            px
        };

        let scenes = [scene([206, 206, 206]), scene([222, 222, 222])];
        // Source frames are the scene itself: Small encodes at
        // full resolution, so the only error left is
        // palette/threshold error.
        let frames: Vec<EncodeFrame> = scenes
            .iter()
            .map(|scene| {
                let mut bgra = Vec::with_capacity(W * H * 4);
                for rgb in scene {
                    bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
                }
                EncodeFrame {
                    width: W as u32,
                    height: H as u32,
                    delay_cs: 10,
                    bgra,
                }
            })
            .collect();

        let grid = QuantGrid::new(Quality::Small.settings().quant_step).unwrap();
        let expected: Vec<Vec<[u8; 3]>> = scenes
            .iter()
            .map(|scene| scene.iter().map(|&rgb| grid.quantize(rgb)).collect())
            .collect();
        let selected_y = 32 + SELECTED_ROW * 13;

        // (mean absolute error, fraction of pixels within 8
        // levels per channel) over the pixels `mask` selects,
        // across both decoded frames.
        let measure = |gif: &[u8], mask: &dyn Fn(usize, usize) -> bool| -> (f64, f64) {
            let decoded = decode_composited(gif);
            assert!(
                (1..=2).contains(&decoded.len()),
                "expected one or two written frames, got {}",
                decoded.len()
            );
            assert_eq!(decoded[0].len(), W * H, "Small keeps full resolution");
            // A coalesced second frame means the first frame is
            // still displayed at that point; measure it as such
            // so a suppressed change reports as stale pixels
            // rather than a missing frame.
            let displayed = [&decoded[0], decoded.last().unwrap()];
            let (mut err, mut within, mut n) = (0f64, 0usize, 0usize);
            for (shown, want) in displayed.iter().zip(&expected) {
                for (i, (&shown_px, &want_px)) in shown.iter().zip(want).enumerate() {
                    if !mask(i % W, i / W) {
                        continue;
                    }
                    let d = [0, 1, 2]
                        .map(|c| (i32::from(shown_px[c]) - i32::from(want_px[c])).unsigned_abs());
                    err += d.iter().sum::<u32>() as f64 / 3.0;
                    within += usize::from(d.iter().all(|&v| v <= 8));
                    n += 1;
                }
            }
            assert!(n > 1_000, "mask covers a real region, got {n} px");
            (err / n as f64, within as f64 / n as f64)
        };
        let ink_mask = |x: usize, y: usize| ink_colours.contains(&scenes[0][y * W + x]);
        let selection_mask = |x: usize, y: usize| {
            (64..312).contains(&x) && (selected_y..selected_y + 13).contains(&y) && !ink_mask(x, y)
        };

        let (out, _, _) = encode(frames, Quality::Small);
        let (ink_err, ink_within) = measure(&out, &ink_mask);
        let (sel_err, sel_within) = measure(&out, &selection_mask);
        // Floors sit well between the current exact result
        // (0 mean error, 100% within 8 on both masks) and the
        // regressions: the beta.4 palette measures ~6.4 mean /
        // 27% within 8 on ink, and a threshold of 16 leaves
        // the selection at 8.0 mean / 50% within 8. Legitimate
        // palette tuning has room; reverting either knob does
        // not.
        assert!(
            ink_err <= 2.0 && ink_within >= 0.90,
            "Small ink colours merged: mean error {ink_err:.2}, \
             {:.1}% within 8 levels (palette too small for UI text?)",
            ink_within * 100.0
        );
        assert!(
            sel_err <= 2.0 && sel_within >= 0.90,
            "Small selection change left stale: mean error {sel_err:.2}, \
             {:.1}% within 8 levels (change threshold too high?)",
            sel_within * 100.0
        );
    }
}
