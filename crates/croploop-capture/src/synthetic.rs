//! Synthetic capture backend: generated frames, no OS APIs.
//! Drives unit tests and the M4 synthetic-source → spool → GIF
//! smoke test on any platform, including headless CI.

use crate::{
    crop_bgra, is_all_black, BorderStatus, CaptureBackend, CaptureConfig, CaptureError,
    CaptureStats, Frame, FrameFlags, SourceInfo, StopReason,
};
use croploop_core::Region;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct SyntheticConfig {
    pub source_width: u32,
    pub source_height: u32,
    /// Virtual time between frames; pts advance by this per frame
    /// regardless of wall clock, so tests are deterministic.
    pub step: Duration,
    /// Stop with `SourceClosed` after this many frames.
    pub frame_limit: Option<u64>,
    /// Generate all-black frames (protected-content simulation).
    pub all_black: bool,
}

impl Default for SyntheticConfig {
    fn default() -> Self {
        Self {
            source_width: 1280,
            source_height: 720,
            step: Duration::from_millis(100),
            frame_limit: None,
            all_black: false,
        }
    }
}

pub struct SyntheticBackend {
    config: SyntheticConfig,
    crop: Region,
    cursor_enabled: bool,
    running: bool,
    frame_index: u64,
    stats: CaptureStats,
    stop_reason: Option<StopReason>,
}

impl SyntheticBackend {
    pub fn new(config: SyntheticConfig) -> Self {
        Self {
            config,
            crop: Region::new(0, 0, 800, 450),
            cursor_enabled: true,
            running: false,
            frame_index: 0,
            stats: CaptureStats::default(),
            stop_reason: None,
        }
    }

    fn render_source(&self) -> Vec<u8> {
        let (w, h) = (self.config.source_width, self.config.source_height);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        if self.config.all_black {
            for i in (0..buf.len()).step_by(4) {
                buf[i + 3] = 255;
            }
            return buf;
        }
        // Moving gradient + a bright block that slides with the
        // frame index, so consecutive frames differ (dirty-rect
        // encoder sees real changes) and crop position matters.
        let block_x = (self.frame_index as u32 * 7) % w.max(1);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                buf[i] = (x * 255 / w.max(1)) as u8;
                buf[i + 1] = (y * 255 / h.max(1)) as u8;
                buf[i + 2] = 64;
                buf[i + 3] = 255;
                if x >= block_x && x < block_x + 40 && y < 40 {
                    buf[i] = 255;
                    buf[i + 1] = 255;
                    buf[i + 2] = 255;
                }
            }
        }
        if self.cursor_enabled {
            // Fake cursor: white 12x12 square near the block.
            for y in 50..62.min(h) {
                for x in block_x..(block_x + 12).min(w) {
                    let i = ((y * w + x) * 4) as usize;
                    buf[i] = 255;
                    buf[i + 1] = 255;
                    buf[i + 2] = 0;
                }
            }
        }
        buf
    }
}

impl CaptureBackend for SyntheticBackend {
    fn name(&self) -> &'static str {
        "synthetic"
    }

    fn supports_cursor_toggle(&self) -> bool {
        true
    }

    fn start(&mut self, config: CaptureConfig) -> Result<(), CaptureError> {
        self.crop = config.crop;
        self.cursor_enabled = config.cursor_enabled;
        self.running = true;
        self.frame_index = 0;
        self.stats = CaptureStats::default();
        self.stop_reason = None;
        Ok(())
    }

    fn stop(&mut self) {
        if self.running && self.stop_reason.is_none() {
            self.stop_reason = Some(StopReason::User);
        }
        self.running = false;
    }

    fn set_crop(&mut self, crop: Region) {
        self.crop = crop;
    }

    fn set_cursor_enabled(&mut self, enabled: bool) -> Result<(), CaptureError> {
        self.cursor_enabled = enabled;
        Ok(())
    }

    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<Frame>, CaptureError> {
        if !self.running {
            return Err(CaptureError::Backend("not started".into()));
        }
        if let Some(limit) = self.config.frame_limit {
            if self.frame_index >= limit {
                self.running = false;
                self.stop_reason = Some(StopReason::SourceClosed);
                return Err(CaptureError::SourceLost("synthetic frame limit".into()));
            }
        }
        let start = std::time::Instant::now();
        let source = self.render_source();
        let stride = self.config.source_width as usize * 4;
        let (region, bgra) = crop_bgra(
            &source,
            self.config.source_width,
            self.config.source_height,
            stride,
            self.crop,
        )
        .ok_or_else(|| CaptureError::Backend("crop outside synthetic source".into()))?;
        self.stats.frames_received += 1;
        self.stats.frames_delivered += 1;
        self.stats.crop_total_us += start.elapsed().as_micros() as u64;
        self.stats.crop_count += 1;
        let frame = Frame {
            region,
            pts: self.config.step * self.frame_index as u32,
            flags: FrameFlags {
                all_black: is_all_black(&bgra),
                hdr_source: false,
            },
            bgra,
        };
        self.frame_index += 1;
        Ok(Some(frame))
    }

    fn stats(&self) -> CaptureStats {
        self.stats
    }

    fn stop_reason(&self) -> Option<StopReason> {
        self.stop_reason
    }

    fn source_info(&self) -> SourceInfo {
        SourceInfo {
            width: self.config.source_width,
            height: self.config.source_height,
            hdr: false,
            color_space: None,
            bits_per_color: None,
        }
    }

    fn border_status(&self) -> BorderStatus {
        BorderStatus::NotRequested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(limit: Option<u64>) -> SyntheticBackend {
        let mut b = SyntheticBackend::new(SyntheticConfig {
            frame_limit: limit,
            ..Default::default()
        });
        b.start(CaptureConfig {
            crop: Region::new(10, 20, 320, 180),
            ..Default::default()
        })
        .unwrap();
        b
    }

    #[test]
    fn delivers_cropped_frames_with_monotonic_pts() {
        let mut b = started(None);
        let mut last = Duration::ZERO;
        for i in 0..5 {
            let f = b.next_frame(Duration::ZERO).unwrap().unwrap();
            assert_eq!(f.region, Region::new(10, 20, 320, 180));
            assert!(f.is_well_formed());
            assert_eq!(f.pts, Duration::from_millis(100 * i));
            assert!(f.pts >= last);
            last = f.pts;
            assert!(!f.flags.all_black);
        }
        assert_eq!(b.stats().frames_delivered, 5);
        assert!(b.stats().crop_avg_us().is_some());
    }

    #[test]
    fn dynamic_crop_takes_effect_next_frame() {
        let mut b = started(None);
        let _ = b.next_frame(Duration::ZERO).unwrap();
        b.set_crop(Region::new(100, 100, 160, 90));
        let f = b.next_frame(Duration::ZERO).unwrap().unwrap();
        assert_eq!(f.region, Region::new(100, 100, 160, 90));
    }

    #[test]
    fn frame_limit_reports_source_closed() {
        let mut b = started(Some(2));
        assert!(b.next_frame(Duration::ZERO).unwrap().is_some());
        assert!(b.next_frame(Duration::ZERO).unwrap().is_some());
        assert!(matches!(
            b.next_frame(Duration::ZERO),
            Err(CaptureError::SourceLost(_))
        ));
        assert_eq!(b.stop_reason(), Some(StopReason::SourceClosed));
    }

    #[test]
    fn all_black_mode_flags_frames() {
        let mut b = SyntheticBackend::new(SyntheticConfig {
            all_black: true,
            ..Default::default()
        });
        b.start(CaptureConfig::default()).unwrap();
        let f = b.next_frame(Duration::ZERO).unwrap().unwrap();
        assert!(f.flags.all_black);
    }

    #[test]
    fn stop_is_idempotent_and_sets_user_reason() {
        let mut b = started(None);
        b.stop();
        b.stop();
        assert_eq!(b.stop_reason(), Some(StopReason::User));
        assert!(b.next_frame(Duration::ZERO).is_err());
    }
}
