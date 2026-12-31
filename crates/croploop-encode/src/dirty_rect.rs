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

/// Thin frames to at most `max_fps`, merging each dropped frame's
/// delay into the previous kept frame. Total duration is preserved
/// and the final frame is always kept, so the end state is shown.
/// Error diffusion on the keep deadline gives the right average
/// rate even when frame delays do not divide the interval (20 fps
/// to a 15 fps cap keeps 3 of every 4 frames, delays 5/5/10 cs).
fn thin_frames(frames: Vec<ScaledFrame>, max_fps: u32) -> (Vec<ScaledFrame>, u64) {
    if max_fps == 0 || frames.len() < 2 {
        return (frames, 0);
    }
    let interval_cs = 100.0 / f64::from(max_fps);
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
                settings.busy_max_fps,
            )
        } else {
            (
                settings.max_colors,
                settings.change_threshold,
                settings.perceptual_threshold,
                settings.max_fps,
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
    fn small_preset_scales_down() {
        let (out, _, _) = encode(vec![solid(1920, 1080, [10, 20, 30], 10)], Quality::Small);
        // Logical screen width/height at bytes 6..10, little-endian.
        assert_eq!(u16::from_le_bytes([out[6], out[7]]), 960);
        assert_eq!(u16::from_le_bytes([out[8], out[9]]), 540);
    }

    #[test]
    fn change_threshold_suppresses_near_identical_frames() {
        // A 4-level shift is within Balanced's threshold (8): the
        // frame coalesces. A 60-level shift redraws.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [104, 102, 100], 5),
            solid(32, 32, [160, 100, 100], 5),
        ];
        let (_, stats, enc) = encode(frames, Quality::Balanced);
        assert_eq!(stats.frames_written, 2);
        assert_eq!(enc.coalesced, 1);

        // An 8/4-level R/G shift is within Balanced's max-channel
        // threshold (8) but exceeds Sharp's perceptual threshold
        // (weighted RMS ~5.3 > 5): Balanced coalesces, Sharp
        // redraws.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [110, 106, 100], 5),
        ];
        let (_, stats, _) = encode(frames.clone(), Quality::Balanced);
        assert_eq!(stats.frames_written, 1);
        let (_, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, 2);

        // A blue-only shift of 12 levels is within Sharp's
        // perceptual threshold (weighted RMS ~5.7 > 5 redraws;
        // 8 levels is ~3.8 and coalesces), where a max-channel
        // threshold of 5 would redraw both.
        let frames = vec![
            solid(32, 32, [100, 100, 100], 5),
            solid(32, 32, [100, 100, 108], 5),
        ];
        let (_, stats, _) = encode(frames, Quality::Sharp);
        assert_eq!(stats.frames_written, 1);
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
}
