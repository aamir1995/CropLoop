//! CropLoop capture: platform backends behind one trait.
//!
//! Engine crate — no Tauri dependency. M3 implements Windows
//! Graphics Capture; ScreenCaptureKit (macOS), portal + PipeWire
//! (Wayland) and X11 arrive in their stages. A synthetic backend
//! drives tests and the M4 end-to-end smoke test on any platform.
//!
//! Model (plan §6): a source stream plus a dynamic crop. The frame
//! can move while recording, so the backend captures the monitor
//! and applies the crop per frame, as close to the GPU as the
//! platform allows (Windows: `CopySubresourceRegion` of just the
//! crop box into a staging texture, then a measured CPU row copy).
//!
//! Crop coordinates are relative to the capture source's top-left,
//! in physical pixels. Converting the frame's screen coordinates to
//! source-relative ones is the caller's job (M4), using the monitor
//! rect the backend reports.

mod click;
mod synthetic;
#[cfg(windows)]
mod windows;

pub use click::ClickPoller;
pub use synthetic::{SyntheticBackend, SyntheticConfig};
#[cfg(windows)]
pub use windows::{exclude_window_from_capture, verify_own_window_exclusion, WgcBackend};

use croploop_core::Region;
use std::time::Duration;

/// Per-frame flags the record flow / result screen may surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameFlags {
    /// Every pixel black: protected content (DRM video) or a
    /// display that stopped compositing. Heuristic, not proof —
    /// a genuinely black screen looks identical.
    pub all_black: bool,
    /// Source monitor reports an HDR colour space (PQ/HLG). Frames
    /// are still delivered as BGRA8; the OS tone-maps. Flagged so
    /// the UI can warn colours may look washed out.
    pub hdr_source: bool,
}

/// One captured frame, tightly packed BGRA8, cropped to `region`
/// (source-relative). The spool only ever sees cropped frames.
#[derive(Debug, Clone)]
pub struct Frame {
    pub region: Region,
    /// Monotonic timestamp relative to capture start. Paused time
    /// is excluded by the record flow (M4), not here.
    pub pts: Duration,
    pub bgra: Vec<u8>,
    pub flags: FrameFlags,
}

impl Frame {
    pub fn expected_len(region: Region) -> usize {
        region.area() as usize * 4
    }

    pub fn is_well_formed(&self) -> bool {
        self.bgra.len() == Self::expected_len(self.region)
    }
}

#[derive(Debug)]
pub enum CaptureError {
    /// Permission/consent not granted. The UI onboards, not errors.
    PermissionDenied(String),
    /// Source went away mid-recording (display disconnect, session
    /// closed). Caller stops cleanly and saves the take.
    SourceLost(String),
    Unsupported(String),
    Backend(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            CaptureError::SourceLost(m) => write!(f, "capture source lost: {m}"),
            CaptureError::Unsupported(m) => write!(f, "unsupported: {m}"),
            CaptureError::Backend(m) => write!(f, "capture backend error: {m}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Why capture ended without the user pressing Stop. M4 uses this
/// to stop-and-save instead of discarding (plan §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    User,
    /// Display disconnected, resized or scale-changed mid-take.
    DisplayChanged,
    /// OS closed the capture session (sharing indicator, etc.).
    SourceClosed,
}

/// What to do about the yellow capture border (Windows 11+).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderPreference {
    /// Leave the OS border as-is.
    Keep,
    /// Ask for borderless consent; keep the border if refused.
    /// Removal needs build 20348+, user consent and the
    /// `graphicsCaptureWithoutBorder` package capability, so an
    /// unpackaged build normally lands on `NotDeclaredByApp`.
    #[default]
    RemoveIfConsented,
}

/// Outcome of a border-removal attempt. Anything but `Removed`
/// means the border stays and recording continues regardless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderStatus {
    NotRequested,
    Removed,
    ConsentDenied,
    /// Capability not declared — expected for unpackaged builds.
    NotDeclaredByApp,
    DeniedBySystem,
    /// Consent prompt did not resolve in time, or API error.
    Unavailable,
    /// OS build has no border API (pre-20348): border always shown.
    Unsupported,
}

#[derive(Debug, Clone, Copy)]
pub struct CaptureConfig {
    /// Source-relative crop region.
    pub crop: Region,
    pub cursor_enabled: bool,
    pub border: BorderPreference,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            crop: Region::new(0, 0, 800, 450),
            cursor_enabled: true,
            border: BorderPreference::default(),
        }
    }
}

/// Capture source description for diagnostics / UI warnings.
#[derive(Debug, Clone, Default)]
pub struct SourceInfo {
    pub width: u32,
    pub height: u32,
    pub hdr: bool,
    pub color_space: Option<String>,
    pub bits_per_color: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureStats {
    pub frames_received: u64,
    pub frames_delivered: u64,
    /// Frames received but not delivered (readback failure, size
    /// change). Their timestamps still advance the timeline.
    pub frames_dropped: u64,
    pub crop_total_us: u64,
    pub crop_count: u64,
}

impl CaptureStats {
    pub fn crop_avg_us(&self) -> Option<u64> {
        (self.crop_count > 0).then(|| self.crop_total_us / self.crop_count)
    }
}

/// A platform capture backend, created per recording.
pub trait CaptureBackend {
    fn name(&self) -> &'static str;
    fn supports_cursor_toggle(&self) -> bool;
    /// Begin capturing. `crop` in the config is source-relative.
    fn start(&mut self, config: CaptureConfig) -> Result<(), CaptureError>;
    /// Stop capture and release the source. Idempotent.
    fn stop(&mut self);
    /// Move/resize the crop; takes effect on the next frame.
    fn set_crop(&mut self, crop: Region);
    fn set_cursor_enabled(&mut self, enabled: bool) -> Result<(), CaptureError>;
    /// Next frame, waiting up to `timeout`. `Ok(None)` is a
    /// static-screen tick: no new frame, but the caller's clock
    /// still advances (plan §7). `Err(SourceLost)` after a
    /// disconnect — check `stop_reason()` and save the take.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, CaptureError>;
    fn stats(&self) -> CaptureStats;
    fn stop_reason(&self) -> Option<StopReason>;
    fn source_info(&self) -> SourceInfo;
    fn border_status(&self) -> BorderStatus;
}

/// Crop a tightly packed or strided BGRA8 source to `crop`,
/// clamped to the source bounds. Returns the actual region used
/// and tightly packed pixels, or `None` when there is no overlap.
pub fn crop_bgra(
    src: &[u8],
    src_width: u32,
    src_height: u32,
    stride: usize,
    crop: Region,
) -> Option<(Region, Vec<u8>)> {
    let actual = crop.clamped_to(Region::new(0, 0, src_width, src_height))?;
    let row_bytes = actual.width as usize * 4;
    let mut dst = vec![0u8; row_bytes * actual.height as usize];
    for row in 0..actual.height as usize {
        let s = (actual.y as usize + row) * stride + actual.x as usize * 4;
        let d = row * row_bytes;
        dst[d..d + row_bytes].copy_from_slice(src.get(s..s + row_bytes)?);
    }
    Some((actual, dst))
}

/// True when every pixel's B, G and R channels are zero (alpha
/// ignored). Early-exits on the first non-black pixel, so the
/// common case costs one pixel; a truly black frame costs a scan.
pub fn is_all_black(bgra: &[u8]) -> bool {
    !bgra.is_empty()
        && (0..bgra.len() / 4)
            .all(|i| bgra[4 * i] == 0 && bgra[4 * i + 1] == 0 && bgra[4 * i + 2] == 0)
}

/// Converts raw monotonic timestamps (100 ns units, as WGC's
/// `SystemRelativeTime` reports) to pts relative to an origin,
/// clamped non-decreasing so quantization never sees time go
/// backwards even if the OS clock jitters.
#[derive(Debug, Clone, Copy)]
pub struct PtsTracker {
    origin_100ns: i64,
    last: Duration,
}

impl PtsTracker {
    pub fn new(origin_100ns: i64) -> Self {
        Self {
            origin_100ns,
            last: Duration::ZERO,
        }
    }

    pub fn pts(&mut self, raw_100ns: i64) -> Duration {
        let delta = (raw_100ns - self.origin_100ns).max(0) as u64;
        let pts = Duration::from_nanos(delta * 100).max(self.last);
        self.last = pts;
        pts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_well_formedness_checks_bgra_length() {
        let region = Region::new(0, 0, 800, 450);
        let frame = Frame {
            region,
            pts: Duration::from_millis(100),
            bgra: vec![0; Frame::expected_len(region)],
            flags: FrameFlags::default(),
        };
        assert!(frame.is_well_formed());
        assert_eq!(Frame::expected_len(region), 800 * 450 * 4);
        let truncated = Frame {
            bgra: vec![0; 16],
            ..frame
        };
        assert!(!truncated.is_well_formed());
    }

    #[test]
    fn crop_copies_the_right_pixels_with_stride() {
        // 4x3 source, pixel value = x + y*10 in B channel, padded stride.
        let (w, h, stride) = (4u32, 3u32, 4 * 4 + 8);
        let mut src = vec![0xEEu8; stride * h as usize];
        for y in 0..h {
            for x in 0..w {
                src[y as usize * stride + x as usize * 4] = (x + y * 10) as u8;
            }
        }
        let (actual, dst) = crop_bgra(&src, w, h, stride, Region::new(1, 1, 2, 2)).unwrap();
        assert_eq!(actual, Region::new(1, 1, 2, 2));
        assert_eq!(dst.len(), 2 * 2 * 4);
        assert_eq!([dst[0], dst[4], dst[8], dst[12]], [11, 12, 21, 22]);
    }

    #[test]
    fn crop_clamps_to_source_and_rejects_no_overlap() {
        let src = vec![7u8; 4 * 4 * 4];
        let (actual, dst) = crop_bgra(&src, 4, 4, 16, Region::new(3, 3, 100, 100)).unwrap();
        assert_eq!(actual, Region::new(3, 3, 1, 1));
        assert_eq!(dst.len(), 4);
        assert!(crop_bgra(&src, 4, 4, 16, Region::new(10, 0, 5, 5)).is_none());
        assert!(crop_bgra(&src, 4, 4, 16, Region::new(0, 0, 0, 5)).is_none());
    }

    #[test]
    fn black_detection_ignores_alpha_and_empty() {
        assert!(is_all_black(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(!is_all_black(&[0, 0, 0, 255, 0, 0, 1, 255]));
        assert!(!is_all_black(&[]));
    }

    #[test]
    fn pts_never_goes_backwards() {
        let mut t = PtsTracker::new(1_000_000);
        assert_eq!(t.pts(1_000_000), Duration::ZERO);
        assert_eq!(t.pts(2_000_000), Duration::from_millis(100));
        // Jitter / out-of-order delivery clamps to the last pts.
        assert_eq!(t.pts(1_500_000), Duration::from_millis(100));
        assert_eq!(t.pts(500_000), Duration::from_millis(100));
        assert_eq!(t.pts(3_000_000), Duration::from_millis(200));
    }

    #[test]
    fn stats_crop_average() {
        let mut s = CaptureStats::default();
        assert_eq!(s.crop_avg_us(), None);
        s.crop_total_us = 1000;
        s.crop_count = 4;
        assert_eq!(s.crop_avg_us(), Some(250));
    }
}
