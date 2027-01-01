//! Timing rules from plan §7, ported from the Spike 4 prototype
//! (`spikes/spike4-encoder/timing.py` + `test_timing.py`).
//!
//! - Presentation time = elapsed minus paused intervals (caller
//!   supplies pts, in seconds or [`Duration`]).
//! - `q = round(pts * 100)` centiseconds, enforced strictly
//!   increasing with a minimum delay of [`MIN_DELAY_CS`].
//! - Static periods: no frames arrive; the next frame's timestamp
//!   (or the stop clock) carries the gap. Delays are differences of
//!   quantized pts, never an assumed schedule.
//! - Frames quantizing to the same tick are spaced by the minimum
//!   delay here; identical-*content* coalescing happens in the
//!   encoder, which merges their delays back together. The
//!   [`frame_delay_cs`](crate::frame_delay_cs) helper reports
//!   same-tick pairs as `None` for callers that coalesce earlier.

use crate::MIN_DELAY_CS;
use std::time::Duration;

/// Quantize presentation timestamps (seconds, ascending) into
/// per-frame delays in centiseconds. `stop_pts` is the presentation
/// time at Stop and sets the final frame's duration, so a static
/// tail is carried by the stop clock.
pub fn quantize_delays(pts_list: &[f64], stop_pts: f64) -> Vec<u32> {
    if pts_list.is_empty() {
        return Vec::new();
    }
    let min = u64::from(MIN_DELAY_CS);
    let mut qs: Vec<u64> = Vec::with_capacity(pts_list.len());
    for &pts in pts_list {
        let mut q = (pts * 100.0).round().max(0.0) as u64;
        if let Some(&prev) = qs.last() {
            if q < prev + min {
                q = prev + min; // strictly increasing, min delay 2cs
            }
        }
        qs.push(q);
    }
    let stop_q = ((stop_pts * 100.0).round().max(0.0) as u64).max(qs[qs.len() - 1] + min);
    let mut delays: Vec<u32> = qs.windows(2).map(|w| (w[1] - w[0]) as u32).collect();
    delays.push((stop_q - qs[qs.len() - 1]) as u32);
    delays
}

/// [`Duration`] wrapper around [`quantize_delays`].
pub fn quantize_delays_duration(pts_list: &[Duration], stop_pts: Duration) -> Vec<u32> {
    let secs: Vec<f64> = pts_list.iter().map(|d| d.as_secs_f64()).collect();
    quantize_delays(&secs, stop_pts.as_secs_f64())
}

/// Frame-rate limiter that holds the newest frame and emits it on
/// the next tick, so a single change followed by a static screen
/// still reaches the GIF. Emits immediately at start/resume;
/// [`flush`](HoldNewestLimiter::flush) on stop.
///
/// Generic over the frame payload; timestamps are presentation
/// seconds (monotonic, pause-excluded).
#[derive(Debug, Clone)]
pub struct HoldNewestLimiter<F> {
    interval: f64,
    next_tick: Option<f64>,
    held: Option<(f64, F)>,
}

impl<F> HoldNewestLimiter<F> {
    pub fn new(fps: f64) -> Self {
        assert!(fps > 0.0, "fps must be positive");
        Self {
            interval: 1.0 / fps,
            next_tick: None,
            held: None,
        }
    }

    /// (Re)start at time `t`: the next offered frame emits
    /// immediately. Used at record start and on resume.
    pub fn start(&mut self, t: f64) {
        self.next_tick = Some(t);
        self.held = None;
    }

    fn advance_tick_past(&mut self, t: f64) {
        // Advance past `t` without accumulating drift debt.
        if let Some(mut tick) = self.next_tick {
            while tick <= t {
                tick += self.interval;
            }
            self.next_tick = Some(tick);
        }
    }

    /// Offer a captured frame; returns frames to emit (0 or 1).
    /// A newer frame replaces a held older one, which is dropped.
    pub fn offer(&mut self, pts: f64, frame: F) -> Vec<(f64, F)> {
        if self.next_tick.is_none() {
            self.start(pts);
        }
        self.held = Some((pts, frame)); // newest wins
        if pts >= self.next_tick.unwrap() {
            let out = vec![self.held.take().unwrap()];
            self.advance_tick_past(pts);
            return out;
        }
        Vec::new()
    }

    /// Timer tick: emit the held frame if its tick has arrived.
    pub fn poll(&mut self, t: f64) -> Vec<(f64, F)> {
        let due = matches!(self.next_tick, Some(tick) if t >= tick);
        if due && self.held.is_some() {
            let out = vec![self.held.take().unwrap()];
            self.advance_tick_past(t);
            return out;
        }
        Vec::new()
    }

    /// On stop: emit whatever is held so the last change is not lost.
    pub fn flush(&mut self) -> Vec<(f64, F)> {
        self.held.take().into_iter().collect()
    }

    pub fn has_held(&self) -> bool {
        self.held.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic xorshift64* RNG standing in for Python's
    /// seeded `random` in the prototype tests; distributions and
    /// assertions are the same, exact draws differ.
    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed ^ 0x9e37_79b9_7f4a_7c15)
        }
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
            let u = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
            lo + u * (hi - lo)
        }
        fn random(&mut self) -> f64 {
            self.uniform(0.0, 1.0)
        }
    }

    // Ported from test_timing.py (11 checks; the fps loop covers
    // every supported rate, 24/30 included).

    #[test]
    fn strictly_increasing_min_delay() {
        let mut rng = Rng::new(1);
        let mut pts: Vec<f64> = (0..2000).map(|_| rng.uniform(0.0, 30.0)).collect();
        pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let delays = quantize_delays(&pts, 30.0);
        assert!(delays.iter().all(|&d| d >= MIN_DELAY_CS));
    }

    #[test]
    fn static_gap_stop_clock() {
        // One change at t=1, then static until stop at t=10.
        assert_eq!(quantize_delays(&[0.0, 1.0], 10.0), vec![100, 900]);
    }

    #[test]
    fn same_tick_coalesce_pressure() {
        // Burst of frames inside one centisecond: pushed apart by
        // min delay (identical content is coalesced by the encoder).
        let delays = quantize_delays(&[0.0, 0.001, 0.002, 0.003], 0.1);
        assert!(delays.iter().all(|&d| d >= MIN_DELAY_CS), "{delays:?}");
    }

    #[test]
    fn hold_newest_single_change_then_static() {
        for fps in [5.0, 10.0, 12.0, 15.0, 20.0, 24.0, 30.0] {
            let mut lim = HoldNewestLimiter::new(fps);
            let mut emitted: Vec<(f64, &str)> = Vec::new();
            let change_t = 0.37;
            for k in 0..=180 {
                // Capture offers at 60Hz for 3 seconds.
                let t = f64::from(k) / 60.0;
                let frame = if t >= change_t { "changed" } else { "initial" };
                emitted.extend(lim.offer(t, frame));
                emitted.extend(lim.poll(t));
            }
            emitted.extend(lim.flush());
            let first_changed = emitted
                .iter()
                .find(|(_, f)| *f == "changed")
                .map(|(p, _)| *p)
                .expect("changed frame must be emitted");
            assert!(
                first_changed - change_t <= 1.0 / fps + 1e-9,
                "fps={fps}: first changed at {first_changed}, change at {change_t}"
            );
        }
    }

    #[test]
    fn hold_newest_keeps_newest_not_oldest() {
        let mut lim = HoldNewestLimiter::new(10.0);
        let mut emitted = lim.offer(0.0, "a"); // immediate at start
        emitted.extend(lim.offer(0.02, "b")); // held
        emitted.extend(lim.offer(0.05, "c")); // replaces b
        emitted.extend(lim.poll(0.1)); // tick emits c, never b
        let frames: Vec<&str> = emitted.iter().map(|(_, f)| *f).collect();
        assert_eq!(frames, vec!["a", "c"]);
    }

    #[test]
    fn duration_error_2min_with_drops() {
        let mut rng = Rng::new(7);
        let fps = 10.0;
        let mut pts = Vec::new();
        let mut t = 0.0;
        while t < 120.0 {
            if rng.random() > 0.08 {
                // 8% dropped frames, capture jitter
                pts.push(t + rng.uniform(-0.004, 0.004));
            }
            t += 1.0 / fps;
            if rng.random() < 0.01 {
                t += rng.uniform(0.5, 3.0); // static gaps
            }
        }
        pts.retain(|&p| p < 120.0);
        pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let delays = quantize_delays(&pts, 120.0);
        let total_cs: u64 = delays.iter().map(|&d| u64::from(d)).sum();
        let err_ms = (total_cs * 10).abs_diff(120_000);
        assert!(err_ms <= 10, "total {total_cs}cs, error {err_ms}ms");
    }

    #[test]
    fn pause_excluded_by_caller_pts() {
        // Caller subtracts paused intervals; a 5s pause must not
        // add duration.
        let delays = quantize_delays(&[0.0, 0.1, 0.2], 0.3);
        assert_eq!(delays.iter().sum::<u32>(), 30);
    }

    #[test]
    fn empty_and_duration_wrapper() {
        assert!(quantize_delays(&[], 1.0).is_empty());
        let delays = quantize_delays_duration(
            &[Duration::ZERO, Duration::from_millis(100)],
            Duration::from_millis(250),
        );
        assert_eq!(delays, vec![10, 15]);
    }

    #[test]
    fn resume_emits_immediately() {
        let mut lim = HoldNewestLimiter::new(10.0);
        assert_eq!(lim.offer(0.0, "a").len(), 1);
        assert!(lim.offer(0.02, "b").is_empty());
        lim.start(5.0); // resume: held frame dropped, next immediate
        assert!(!lim.has_held());
        assert_eq!(lim.offer(5.0, "c").len(), 1);
    }
}
