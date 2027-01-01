//! Click-highlight compositing at encode time (beta.5).
//!
//! Clicks are recorded as spool overlay metadata (region-relative
//! point + presentation timestamp, paused time excluded) and
//! turned into pixels only here, so the spool stays a faithful
//! capture and re-exports at any quality/thinning get the same
//! rings. A ring lives ~300 ms: it expands and fades across
//! whatever frames fall inside that window. When a frame's delay
//! spans ring time with no captured frame inside it (static
//! screen, or the click frame dropped by thinning), the frame is
//! split at 100 ms ring steps — total duration is preserved and
//! the extra frames differ only in the ring, so the dirty-rect
//! encoder writes them as small sub-rectangles.

use croploop_core::MIN_DELAY_CS;
use croploop_encode::EncodeFrame;
use croploop_spool::SpoolFrame;

/// Ring lifetime in centiseconds (~300 ms).
pub(crate) const RING_LIFE_CS: u64 = 30;
/// Ring redraw step when a long frame delay is split.
const RING_STEP_CS: u64 = 10;

/// One recorded click: presentation time and region-relative
/// point, as stored in spool overlay metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClickMark {
    pub pts_cs: u64,
    pub x: i32,
    pub y: i32,
}

/// Clicks carried by a spool's frames, in spool order. A click
/// flag without a point (never written by this app) is ignored:
/// there is nowhere to draw it.
pub(crate) fn collect_clicks(frames: &[SpoolFrame]) -> Vec<ClickMark> {
    frames
        .iter()
        .filter_map(|frame| match (frame.overlay.click, frame.overlay.cursor) {
            (true, Some((x, y))) => Some(ClickMark {
                pts_cs: frame.pts_cs,
                x,
                y,
            }),
            _ => None,
        })
        .collect()
}

/// Turn selected spool frames `(pts_cs, delay_cs, bgra)` into
/// encoder frames with click rings composited. With no clicks
/// this is a pass-through (no pixel copies). Delays always sum
/// to the input delays, and no output delay is below
/// [`MIN_DELAY_CS`] unless the input already was.
pub(crate) fn composite_frames(
    selected: Vec<(u64, u32, Vec<u8>)>,
    clicks: &[ClickMark],
    width: u32,
    height: u32,
) -> Vec<EncodeFrame> {
    if clicks.is_empty() {
        return selected
            .into_iter()
            .map(|(_, delay_cs, bgra)| EncodeFrame {
                width,
                height,
                delay_cs,
                bgra,
            })
            .collect();
    }
    let mut out = Vec::with_capacity(selected.len());
    for (start_cs, delay_cs, bgra) in selected {
        let end_cs = start_cs + u64::from(delay_cs);
        // Split points inside this frame where the ring picture
        // changes: a click starting mid-frame (its own frame was
        // thinned away) and each 100 ms step of a live ring.
        let mut boundaries: Vec<u64> = Vec::new();
        for click in clicks {
            if click.pts_cs + RING_LIFE_CS <= start_cs || click.pts_cs >= end_cs {
                continue;
            }
            let mut t = click.pts_cs;
            while t < click.pts_cs + RING_LIFE_CS {
                if t > start_cs && t < end_cs {
                    boundaries.push(t - start_cs);
                }
                t += RING_STEP_CS;
            }
            // Ring expiry inside the frame also needs a boundary,
            // or the last ring step would be held for the whole
            // remaining delay (a frozen ring on a static tail).
            let expiry = click.pts_cs + RING_LIFE_CS;
            if expiry > start_cs && expiry < end_cs {
                boundaries.push(expiry - start_cs);
            }
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        // Keep every segment at or above the GIF minimum delay:
        // a 1cs segment would be clamped by players and stretch
        // the take. Dropping a boundary only shifts that ring
        // step by a centisecond or two.
        let min = u64::from(MIN_DELAY_CS);
        let mut offsets: Vec<u64> = vec![0];
        for boundary in boundaries {
            if boundary - offsets[offsets.len() - 1] >= min && u64::from(delay_cs) - boundary >= min
            {
                offsets.push(boundary);
            }
        }

        for (index, &offset) in offsets.iter().enumerate() {
            let segment_end = offsets
                .get(index + 1)
                .copied()
                .unwrap_or(u64::from(delay_cs));
            let segment_delay = (segment_end - offset) as u32;
            let segment_start = start_cs + offset;
            let live: Vec<&ClickMark> = clicks
                .iter()
                .filter(|click| {
                    segment_start >= click.pts_cs && segment_start - click.pts_cs < RING_LIFE_CS
                })
                .collect();
            // Each segment owns its pixels (the ring differs per
            // segment); the no-click pass-through above is the
            // only path that moves frames without copying.
            let mut pixels = bgra.clone();
            for click in live {
                draw_click_ring(
                    &mut pixels,
                    width,
                    height,
                    click.x,
                    click.y,
                    segment_start - click.pts_cs,
                );
            }
            out.push(EncodeFrame {
                width,
                height,
                delay_cs: segment_delay,
                bgra: pixels,
            });
        }
    }
    out
}

/// Blend one BGRA pixel toward an RGB colour by `alpha` (0..=1).
fn blend(bgra: &mut [u8], index: usize, rgb: (u8, u8, u8), alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let alpha = alpha.min(1.0);
    let (r, g, b) = rgb;
    for (channel, target) in [(0, b), (1, g), (2, r)] {
        let dst = f32::from(bgra[index + channel]);
        bgra[index + channel] = (dst + (f32::from(target) - dst) * alpha).round() as u8;
    }
    bgra[index + 3] = 255;
}

/// Draw one ring of age `age_cs` (0..<[`RING_LIFE_CS`]) centred
/// on the region-relative point `(cx, cy)`, clipped to the
/// canvas. Expanding ease-out radius, fading alpha, bright
/// accent core over a white edge so it reads on light and dark
/// content alike, plus a centre dot that marks the exact point
/// while the ring is young.
pub(crate) fn draw_click_ring(
    bgra: &mut [u8],
    width: u32,
    height: u32,
    cx: i32,
    cy: i32,
    age_cs: u64,
) {
    if age_cs >= RING_LIFE_CS || width == 0 || height == 0 {
        return;
    }
    if bgra.len() < (width * height * 4) as usize {
        return;
    }
    let t = age_cs as f32 / RING_LIFE_CS as f32;
    let ease_out = 1.0 - (1.0 - t).powi(3);
    let max_radius = (width.min(height) as f32 * 0.045).clamp(14.0, 40.0);
    let radius = max_radius * (0.25 + 0.75 * ease_out);
    let thickness = (max_radius * 0.16).clamp(2.5, 6.0);
    let alpha = 0.95 * (1.0 - t).powf(0.7);

    let reach = (radius + thickness + 2.0).ceil() as i32;
    let x0 = (cx - reach).max(0);
    let x1 = (cx + reach).min(width as i32 - 1);
    let y0 = (cy - reach).max(0);
    let y1 = (cy + reach).min(height as i32 - 1);
    // Accent blue (the app's dark-surface accent, bright enough
    // for light content once edged in white).
    const ACCENT: (u8, u8, u8) = (0x4c, 0xc2, 0xff);
    const WHITE: (u8, u8, u8) = (255, 255, 255);

    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = (x - cx) as f32;
            let dy = (y - cy) as f32;
            let dist = (dx * dx + dy * dy).sqrt();
            let index = ((y as u32 * width + x as u32) * 4) as usize;
            // Centre dot, fading faster than the ring.
            if dist <= 3.0 {
                let coverage = (3.5 - dist).clamp(0.0, 1.0);
                blend(bgra, index, ACCENT, alpha * (1.0 - t) * coverage);
            }
            let band = (dist - radius).abs();
            // White edge, one pixel wider than the accent core.
            let edge_coverage = (thickness / 2.0 + 1.0 - band).clamp(0.0, 1.0);
            if edge_coverage > 0.0 {
                blend(bgra, index, WHITE, alpha * 0.85 * edge_coverage);
            }
            let core_coverage = (thickness / 2.0 + 0.5 - band).clamp(0.0, 1.0);
            if core_coverage > 0.0 {
                blend(bgra, index, ACCENT, alpha * core_coverage);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use croploop_spool::OverlayMetadata;

    fn solid(width: u32, height: u32, rgb: (u8, u8, u8)) -> Vec<u8> {
        let mut bgra = Vec::new();
        for _ in 0..width * height {
            bgra.extend_from_slice(&[rgb.2, rgb.1, rgb.0, 255]);
        }
        bgra
    }

    fn pixel(bgra: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
        let i = ((y * width + x) * 4) as usize;
        (bgra[i + 2], bgra[i + 1], bgra[i])
    }

    #[test]
    fn ring_expands_fades_and_expires() {
        let (w, h) = (320, 180);
        let base = solid(w, h, (40, 40, 40));

        let mut young = base.clone();
        draw_click_ring(&mut young, w, h, 160, 90, 0);
        // Centre dot and a small ring are drawn; far pixels are not.
        assert_ne!(pixel(&young, w, 160, 90), (40, 40, 40));
        assert_eq!(pixel(&young, w, 10, 10), (40, 40, 40));
        // max_radius = 180*0.045 = 8.1 -> clamped to 14; young
        // radius is 3.5, so 12px out is still clean...
        assert_eq!(pixel(&young, w, 172, 90), (40, 40, 40));

        let mut old = base.clone();
        draw_click_ring(&mut old, w, h, 160, 90, 20);
        // ...but at 200ms the ring has expanded past 12px.
        assert_ne!(pixel(&old, w, 172, 90), (40, 40, 40));

        // Fading: the same ring pixel is blended less strongly
        // late in the ring's life than early (compare blue
        // channel lift over the dark base at each age's radius).
        let lift = |age: u64| {
            let mut frame = base.clone();
            draw_click_ring(&mut frame, w, h, 160, 90, age);
            // Scan the row for the strongest blue lift.
            (0..w)
                .map(|x| i32::from(pixel(&frame, w, x, 90).2) - 40)
                .max()
                .unwrap()
        };
        assert!(
            lift(0) > lift(20),
            "ring must fade: {} vs {}",
            lift(0),
            lift(20)
        );
        assert!(lift(20) > 0);

        // Expired rings draw nothing.
        let mut expired = base.clone();
        draw_click_ring(&mut expired, w, h, 160, 90, RING_LIFE_CS);
        assert_eq!(expired, base);
    }

    #[test]
    fn ring_clips_at_canvas_edges() {
        let (w, h) = (64, 48);
        let mut frame = solid(w, h, (200, 200, 200));
        // Corner and near-corner centres must not panic or wrap.
        draw_click_ring(&mut frame, w, h, 0, 0, 5);
        draw_click_ring(&mut frame, w, h, 63, 47, 5);
        assert_ne!(pixel(&frame, w, 0, 0), (200, 200, 200));
    }

    #[test]
    fn static_tail_is_split_so_the_ring_animates() {
        // One frame held for 2s (static screen after the click):
        // split at ring steps + expiry, duration preserved, and
        // the long tail segment carries no ring.
        let (w, h) = (320, 180);
        let base = solid(w, h, (40, 40, 40));
        let clicks = [ClickMark {
            pts_cs: 100,
            x: 160,
            y: 90,
        }];
        let frames = composite_frames(vec![(100, 200, base.clone())], &clicks, w, h);
        let delays: Vec<u32> = frames.iter().map(|f| f.delay_cs).collect();
        assert_eq!(delays, vec![10, 10, 10, 170]);
        assert_eq!(delays.iter().sum::<u32>(), 200);
        for frame in &frames[..3] {
            assert_ne!(frame.bgra, base, "ring segment must be drawn");
        }
        assert_eq!(frames[3].bgra, base, "tail after expiry is clean");
        // Ring grows between the first and last ring segment.
        assert_eq!(pixel(&frames[0].bgra, w, 172, 90), (40, 40, 40));
        assert_ne!(pixel(&frames[2].bgra, w, 172, 90), (40, 40, 40));
    }

    #[test]
    fn click_inside_a_kept_frame_still_appears() {
        // Thinning dropped the click's own frame; the click time
        // falls inside the previous kept frame's delay. The ring
        // must start mid-frame, not vanish or start early.
        let (w, h) = (320, 180);
        let base = solid(w, h, (40, 40, 40));
        let clicks = [ClickMark {
            pts_cs: 10,
            x: 160,
            y: 90,
        }];
        let frames = composite_frames(vec![(0, 20, base.clone())], &clicks, w, h);
        let delays: Vec<u32> = frames.iter().map(|f| f.delay_cs).collect();
        assert_eq!(delays, vec![10, 10]);
        assert_eq!(frames[0].bgra, base);
        assert_ne!(frames[1].bgra, base);
    }

    #[test]
    fn no_clicks_is_a_pass_through_and_tiny_segments_merge() {
        let (w, h) = (64, 48);
        let base = solid(w, h, (1, 2, 3));
        let frames = composite_frames(
            vec![(0, 10, base.clone()), (10, 10, base.clone())],
            &[],
            w,
            h,
        );
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| f.delay_cs == 10 && f.bgra == base));

        // A boundary 1cs after the frame start would leave a
        // sub-minimum segment; it merges instead of splitting.
        let clicks = [ClickMark {
            pts_cs: 0,
            x: 32,
            y: 24,
        }];
        let frames = composite_frames(vec![(29, 11, base)], &clicks, w, h);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].delay_cs, 11);
    }

    #[test]
    fn collect_clicks_needs_flag_and_point() {
        let frame = |pts_cs, cursor, click| SpoolFrame {
            pts_cs,
            bgra: Vec::new(),
            overlay: OverlayMetadata { cursor, click },
        };
        let frames = vec![
            frame(0, Some((1, 2)), false),
            frame(10, None, true),
            frame(20, Some((30, 40)), true),
        ];
        assert_eq!(
            collect_clicks(&frames),
            vec![ClickMark {
                pts_cs: 20,
                x: 30,
                y: 40
            }]
        );
    }
}
