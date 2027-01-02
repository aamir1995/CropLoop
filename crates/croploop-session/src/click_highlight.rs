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
//!
//! Clicks are bounded before compositing (see
//! [`collect_clicks`]): the pending queue is capped while
//! recording, but a long take — or a crafted spool — could
//! otherwise carry an unbounded total, and every extra ring
//! step in a split frame costs a full-frame buffer. Frames
//! with no live ring, and the clean segment of a split frame,
//! are moved into the output rather than cloned.

use croploop_core::MIN_DELAY_CS;
use croploop_encode::EncodeFrame;
use croploop_spool::SpoolFrame;

/// Ring lifetime in centiseconds (~300 ms).
pub(crate) const RING_LIFE_CS: u64 = 30;
/// Ring redraw step when a long frame delay is split.
const RING_STEP_CS: u64 = 10;
/// Most clicks kept for one take. At the live-ring cap below a
/// take gains at most ~27 rings a second, so this covers well
/// past the default two-minute safety stop; beyond it, later
/// clicks are dropped rather than growing without bound.
const MAX_CLICKS: usize = 4096;
/// Most rings alive at once. Eight simultaneous rings is
/// already clutter; the cap also bounds the boundaries (hence
/// split segments) any one moment can create.
const MAX_LIVE_RINGS: usize = 8;
/// Clicks this close in time (one ring step) and within
/// [`COALESCE_RADIUS_PX`] of a kept click coalesce into it:
/// their rings would overlap almost exactly, and click spam
/// at one spot must not mint a ring step per click. A real
/// double-click lands later than this and keeps its ring.
const COALESCE_WINDOW_CS: u64 = RING_STEP_CS;
const COALESCE_RADIUS_PX: i64 = 16;
/// Kept clicks examined per new click when coalescing. In
/// timestamp order the live-ring cap keeps the relevant
/// suffix far shorter than this; the bound only bites on a
/// spool whose timestamps run backwards, where missing a
/// coalesce is harmless but scanning every kept click for
/// every spammed click would not be.
const CLICK_LOOKBACK: usize = 64;

/// One recorded click: presentation time and region-relative
/// point, as stored in spool overlay metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClickMark {
    pub pts_cs: u64,
    pub x: i32,
    pub y: i32,
}

/// Clicks carried by a spool's frames, in timestamp order. A
/// click flag without a point (never written by this app) is
/// ignored: there is nowhere to draw it. The result is
/// bounded and coalesced (see the `MAX_*`/`COALESCE_*`
/// constants), however many click chunks the spool carries.
pub(crate) fn collect_clicks(frames: &[SpoolFrame]) -> Vec<ClickMark> {
    let mut kept = Vec::new();
    for frame in frames {
        if kept.len() >= MAX_CLICKS {
            break;
        }
        if let (true, Some((x, y))) = (frame.overlay.click, frame.overlay.cursor) {
            push_bounded_click(
                &mut kept,
                ClickMark {
                    pts_cs: frame.pts_cs,
                    x,
                    y,
                },
            );
        }
    }
    kept.sort_by_key(|click| click.pts_cs);
    kept
}

/// The same bound applied to clicks handed straight to
/// [`composite_frames`], so its segment count is bounded no
/// matter where the clicks came from. Added memory is at
/// most [`MAX_CLICKS`] marks, however long the input slice.
fn bounded_clicks(clicks: &[ClickMark]) -> Vec<ClickMark> {
    let mut kept = Vec::with_capacity(clicks.len().min(MAX_CLICKS));
    for &click in clicks {
        if kept.len() >= MAX_CLICKS {
            break;
        }
        push_bounded_click(&mut kept, click);
    }
    kept.sort_by_key(|click| click.pts_cs);
    kept
}

/// Keep `click` unless the total cap is reached, it coalesces
/// into a recent nearby click, or [`MAX_LIVE_RINGS`] rings
/// are already alive at its timestamp. Assumes clicks arrive
/// in roughly timestamp order (spool order); a backwards
/// spool can evade the live cap here, but [`bounded_clicks`]
/// re-applies the bound in timestamp order before drawing.
fn push_bounded_click(kept: &mut Vec<ClickMark>, click: ClickMark) {
    if kept.len() >= MAX_CLICKS {
        return;
    }
    let mut live = 0;
    for prev in kept.iter().rev().take(CLICK_LOOKBACK) {
        if prev.pts_cs > click.pts_cs {
            continue;
        }
        let age_cs = click.pts_cs - prev.pts_cs;
        if age_cs >= RING_LIFE_CS {
            // In timestamp order every earlier click is older
            // still, so none of them is live or coalescable.
            break;
        }
        live += 1;
        if age_cs < COALESCE_WINDOW_CS {
            // i64 so crafted extreme coordinates cannot
            // overflow the subtraction.
            let dx = i64::from(click.x) - i64::from(prev.x);
            let dy = i64::from(click.y) - i64::from(prev.y);
            if dx.abs() <= COALESCE_RADIUS_PX
                && dy.abs() <= COALESCE_RADIUS_PX
                && dx * dx + dy * dy <= COALESCE_RADIUS_PX * COALESCE_RADIUS_PX
            {
                return;
            }
        }
    }
    if live < MAX_LIVE_RINGS {
        kept.push(click);
    }
}

/// Turn selected spool frames `(pts_cs, delay_cs, bgra)` into
/// encoder frames with click rings composited. With no clicks
/// this is a pass-through (no pixel copies). Delays always sum
/// to the input delays, and no output delay is below
/// [`MIN_DELAY_CS`] unless the input already was.
///
/// Pixel copies are kept to the minimum a split frame needs:
/// an unsplit frame is drawn on in place and moved (ring or
/// not), and a split frame moves its buffer into one segment
/// — the first clean one when there is one — cloning only
/// the extra segments each split creates. Clicks are
/// bounded/coalesced first (see [`bounded_clicks`]), so the
/// click list, and the segments any one click can mint, stay
/// bounded however many clicks were recorded.
pub(crate) fn composite_frames(
    selected: Vec<(u64, u32, Vec<u8>)>,
    clicks: &[ClickMark],
    width: u32,
    height: u32,
) -> Vec<EncodeFrame> {
    let clicks = bounded_clicks(clicks);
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
    for (start_cs, delay_cs, mut bgra) in selected {
        let end_cs = start_cs.saturating_add(u64::from(delay_cs));
        // Only clicks live somewhere inside this frame can
        // affect it; the sorted list makes that a window, so
        // a frame far from every click costs no scan and no
        // copy, however many clicks the take carries.
        let relevant = relevant_clicks(&clicks, start_cs, end_cs);
        if relevant.is_empty() {
            out.push(EncodeFrame {
                width,
                height,
                delay_cs,
                bgra,
            });
            continue;
        }
        // Split points inside this frame where the ring picture
        // changes: a click starting mid-frame (its own frame was
        // thinned away) and each 100 ms step of a live ring.
        let mut boundaries: Vec<u64> = Vec::new();
        for click in relevant {
            let expiry = click.pts_cs.saturating_add(RING_LIFE_CS);
            let mut t = click.pts_cs;
            while t < expiry {
                if t > start_cs && t < end_cs {
                    boundaries.push(t - start_cs);
                }
                t = t.saturating_add(RING_STEP_CS);
            }
            // Ring expiry inside the frame also needs a boundary,
            // or the last ring step would be held for the whole
            // remaining delay (a frozen ring on a static tail).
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

        if offsets.len() == 1 {
            // No split: draw any live rings in place and move
            // the buffer, clean or ringed.
            for click in live_clicks(relevant, start_cs) {
                draw_click_ring(
                    &mut bgra,
                    width,
                    height,
                    click.x,
                    click.y,
                    start_cs - click.pts_cs,
                );
            }
            out.push(EncodeFrame {
                width,
                height,
                delay_cs,
                bgra,
            });
            continue;
        }

        // Split frame: each segment needs its own buffer, but
        // the original can serve one of them. Prefer the first
        // clean segment for the move (a clean segment should
        // never need a copy made for it while the untouched
        // original is at hand); with no clean segment the last
        // ring segment is drawn in place instead. Segments
        // after the moved clean one clone from it (it holds
        // the untouched base pixels).
        let segments: Vec<(u64, u32, std::ops::Range<usize>)> = offsets
            .iter()
            .enumerate()
            .map(|(index, &offset)| {
                let segment_end = offsets
                    .get(index + 1)
                    .copied()
                    .unwrap_or(u64::from(delay_cs));
                let live = live_range(relevant, start_cs.saturating_add(offset));
                (offset, (segment_end - offset) as u32, live)
            })
            .collect();
        let move_index = segments
            .iter()
            .position(|(_, _, live)| live.is_empty())
            .unwrap_or(segments.len() - 1);
        let out_start = out.len();
        let mut base = Some(bgra);
        for (index, (offset, segment_delay, live)) in segments.into_iter().enumerate() {
            let segment_start = start_cs.saturating_add(offset);
            let mut pixels = if index == move_index {
                base.take().expect("base buffer moved exactly once")
            } else if let Some(base) = &base {
                base.clone()
            } else {
                out[out_start + move_index].bgra.clone()
            };
            for click in &relevant[live] {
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

/// Clicks live somewhere in `[start_cs, end_cs)`, from a
/// timestamp-sorted list. A click expiring exactly at
/// `start_cs` is already gone and excluded.
fn relevant_clicks(clicks: &[ClickMark], start_cs: u64, end_cs: u64) -> &[ClickMark] {
    let lo = clicks.partition_point(|click| click.pts_cs.saturating_add(RING_LIFE_CS) <= start_cs);
    let hi = clicks.partition_point(|click| click.pts_cs < end_cs);
    // `hi` can only fall behind `lo` when saturating addition
    // pins an expiry at u64::MAX; that window is empty.
    &clicks[lo..hi.max(lo)]
}

/// Range of `relevant` (timestamp-sorted) live at
/// `segment_start`: started, and not yet expired.
fn live_range(relevant: &[ClickMark], segment_start: u64) -> std::ops::Range<usize> {
    let lo = relevant
        .partition_point(|click| click.pts_cs.saturating_add(RING_LIFE_CS) <= segment_start);
    let hi = relevant.partition_point(|click| click.pts_cs <= segment_start);
    lo..hi
}

fn live_clicks(relevant: &[ClickMark], segment_start: u64) -> &[ClickMark] {
    &relevant[live_range(relevant, segment_start)]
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
            overlay_only: true,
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

    fn click_frame(pts_cs: u64, x: i32, y: i32) -> SpoolFrame {
        SpoolFrame {
            pts_cs,
            bgra: Vec::new(),
            overlay: OverlayMetadata {
                cursor: Some((x, y)),
                click: true,
            },
            overlay_only: true,
        }
    }

    #[test]
    fn frames_are_moved_not_cloned_unless_a_ring_segment_needs_a_copy() {
        // Pointer identity proves the move: a cloned buffer
        // cannot share the still-live input allocation.
        let (w, h) = (320, 180);
        let base = solid(w, h, (40, 40, 40));
        let clicks = [ClickMark {
            pts_cs: 100,
            x: 160,
            y: 90,
        }];

        // Before the click, on it (unsplit: drawn in place),
        // and exactly at expiry (already gone): all moved.
        let before = base.clone();
        let before_ptr = before.as_ptr();
        let on_click = base.clone();
        let on_click_ptr = on_click.as_ptr();
        let at_expiry = base.clone();
        let at_expiry_ptr = at_expiry.as_ptr();
        let frames = composite_frames(
            vec![
                (0, 10, before),
                (100, 10, on_click),
                (100 + RING_LIFE_CS, 10, at_expiry),
            ],
            &clicks,
            w,
            h,
        );
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].bgra.as_ptr(), before_ptr);
        assert_eq!(frames[0].bgra, base);
        assert_eq!(frames[1].bgra.as_ptr(), on_click_ptr);
        assert_ne!(frames[1].bgra, base, "ring drawn in place");
        assert_eq!(frames[2].bgra.as_ptr(), at_expiry_ptr);
        assert_eq!(frames[2].bgra, base, "expired ring is clean");

        // Split static tail: the clean tail segment is the
        // moved original; only the ring segments are clones.
        let tail = base.clone();
        let tail_ptr = tail.as_ptr();
        let frames = composite_frames(vec![(100, 200, tail)], &clicks, w, h);
        assert_eq!(frames.len(), 4);
        for frame in &frames[..3] {
            assert_ne!(frame.bgra.as_ptr(), tail_ptr);
            assert_ne!(frame.bgra, base);
        }
        assert_eq!(frames[3].bgra.as_ptr(), tail_ptr);
        assert_eq!(frames[3].bgra, base);

        // Split with the clean segment first (click lands
        // mid-frame): the clean segment is moved, the ring
        // segment cloned — never the other way round.
        let head = base.clone();
        let head_ptr = head.as_ptr();
        let inside = [ClickMark {
            pts_cs: 10,
            x: 160,
            y: 90,
        }];
        let frames = composite_frames(vec![(0, 20, head)], &inside, w, h);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].bgra.as_ptr(), head_ptr);
        assert_eq!(frames[0].bgra, base);
        assert_ne!(frames[1].bgra.as_ptr(), head_ptr);
        assert_ne!(frames[1].bgra, base);
    }

    #[test]
    fn click_spam_coalesces_and_is_capped() {
        // Same spot every centisecond: one ring per ring step,
        // not one per click.
        let frames: Vec<SpoolFrame> = (0..1000).map(|pts| click_frame(pts, 50, 50)).collect();
        let clicks = collect_clicks(&frames);
        assert_eq!(clicks.len(), 100);
        assert!(clicks
            .windows(2)
            .all(|pair| pair[1].pts_cs - pair[0].pts_cs == RING_STEP_CS));

        // Nearby within the window coalesces; far away, or
        // after the window, does not.
        let frames = vec![
            click_frame(0, 100, 100),
            click_frame(1, 105, 103),
            click_frame(2, 300, 100),
            click_frame(12, 102, 100),
        ];
        assert_eq!(
            collect_clicks(&frames),
            vec![
                ClickMark {
                    pts_cs: 0,
                    x: 100,
                    y: 100
                },
                ClickMark {
                    pts_cs: 2,
                    x: 300,
                    y: 100
                },
                ClickMark {
                    pts_cs: 12,
                    x: 102,
                    y: 100
                },
            ]
        );

        // Simultaneous clicks at distinct spots stop at the
        // live-ring cap, however many arrive.
        let frames: Vec<SpoolFrame> = (0..1000)
            .map(|i| click_frame(10, (i % 50) * 32, (i / 50) * 32))
            .collect();
        assert_eq!(collect_clicks(&frames).len(), MAX_LIVE_RINGS);

        // And the total is capped even when every click is
        // legitimately spaced (one ring life apart, same spot).
        let frames: Vec<SpoolFrame> = (0..(MAX_CLICKS as u64 + 500))
            .map(|i| click_frame(i * RING_LIFE_CS, 50, 50))
            .collect();
        let clicks = collect_clicks(&frames);
        assert_eq!(clicks.len(), MAX_CLICKS);
        assert_eq!(
            clicks[clicks.len() - 1].pts_cs,
            (MAX_CLICKS as u64 - 1) * RING_LIFE_CS
        );
    }

    #[test]
    fn composite_bounds_spam_segments() {
        // A click every centisecond inside one long static
        // frame must not mint a segment per click: coalescing
        // leaves one ring step per 100 ms, duration intact.
        let (w, h) = (64, 48);
        let base = solid(w, h, (40, 40, 40));
        let clicks: Vec<ClickMark> = (0..10_000)
            .map(|pts_cs| ClickMark {
                pts_cs,
                x: 32,
                y: 24,
            })
            .collect();
        let frames = composite_frames(vec![(0, 10_000, base)], &clicks, w, h);
        assert_eq!(frames.len(), 1000);
        assert!(frames.iter().all(|frame| frame.delay_cs == 10));
        assert_eq!(
            frames.iter().map(|frame| frame.delay_cs).sum::<u32>(),
            10_000
        );
    }

    #[test]
    fn extreme_click_values_do_not_overflow() {
        // Crafted coordinates at the i32 extremes must not
        // overflow the coalesce distance, and a timestamp at
        // the u64 edge must not overflow ring expiry.
        let frames = vec![
            click_frame(0, i32::MIN, i32::MIN),
            click_frame(1, i32::MAX, i32::MAX),
        ];
        assert_eq!(collect_clicks(&frames).len(), 2);

        let (w, h) = (64, 48);
        let base = solid(w, h, (40, 40, 40));
        let start = u64::MAX - 5;
        let clicks = [ClickMark {
            pts_cs: start,
            x: 32,
            y: 24,
        }];
        let frames = composite_frames(vec![(start, 10, base)], &clicks, w, h);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].delay_cs, 10);
    }
}
