//! CropLoop record session: the platform-independent record flow.
//!
//! Engine crate — no Tauri dependency. A [`RecordSession`] owns one
//! capture backend and drives the take lifecycle:
//!
//! ```text
//! Idle --start--> Recording <--pause/resume--> Paused
//!                    |  stop / safety / cap / source lost
//!                    v
//!                 Encoding --encode--> Result
//!                    ^                   |
//!                    +-- make a smaller copy (stays in Result,
//!                        original kept beside the copy)
//! ```
//!
//! Recording is record-to-spool (plan §7): captured frames pass a
//! hold-newest fps limiter, a byte-capped queue and the spool
//! writer; encoding happens only after Stop, from the spool, so a
//! cancelled encode or a crash never loses the take. Presentation
//! time is the backend's monotonic pts minus paused intervals;
//! delays come from actual timestamps, never an assumed schedule.
//!
//! The session is single-threaded and pull-driven: the app calls
//! [`RecordSession::pump`] in a loop (typically on a capture
//! thread) and receives [`SessionEvent`]s through the callback
//! given at construction. Events are delivered synchronously on
//! the calling thread.

mod click_highlight;
mod settings;

#[cfg(test)]
mod tests;

pub use settings::{config_dir, parse_hotkey, settings_path, Hotkey, Settings};

pub use croploop_core::Region;
pub use croploop_encode::{EncoderSettings, MakeSmallerMode, Quality};

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use croploop_capture::{BorderPreference, CaptureBackend, CaptureConfig, CaptureError};
use croploop_core::timing::{quantize_delays, HoldNewestLimiter};
use croploop_core::MIN_DELAY_CS;
use croploop_encode::{DirtyRectEncoder, EncodeError, Encoder};
use croploop_spool::{
    create_spool_file, paths, read_spool_file, OverlayMetadata, SpoolWriter, WriteOutcome,
    DEFAULT_CAP_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Recording,
    Paused,
    /// Recording finished, spool closed, waiting to encode (or an
    /// encode was cancelled and can be retried).
    Encoding,
    /// A GIF has been produced; re-export / discard are available.
    Result,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub fps: u32,
    pub quality: Quality,
    pub save_dir: PathBuf,
    pub spool_dir: PathBuf,
    pub spool_cap_bytes: u64,
    /// Safety stop: recording stops and saves at this presentation
    /// duration, so a forgotten recording cannot run forever.
    pub max_duration: Duration,
    /// Byte cap on the in-memory queue between limiter and spool
    /// writer. Frames arriving while the queue is full are dropped
    /// (and counted) instead of growing memory without bound.
    pub queue_cap_bytes: usize,
    pub cursor_enabled: bool,
    /// Record clicks (fed via
    /// [`RecordSession::note_click`]) as spool overlay metadata
    /// and composite a ring at each click point into the GIF at
    /// encode time. Frozen for the take, like every config field.
    pub click_highlights: bool,
    /// Explicit GIF output path. `None` auto-names the file in
    /// `save_dir` at encode time. Set by the ask-first save
    /// dialog today; an agent/CLI front-end will set it directly,
    /// so output naming is never hard-wired to the human flow.
    pub output_path: Option<PathBuf>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            fps: 10,
            quality: Quality::Balanced,
            save_dir: default_save_dir(),
            spool_dir: paths::cache_dir().unwrap_or_else(|| std::env::temp_dir().join("CropLoop")),
            spool_cap_bytes: DEFAULT_CAP_BYTES,
            max_duration: Duration::from_secs(120),
            queue_cap_bytes: 64 * 1024 * 1024,
            cursor_enabled: true,
            click_highlights: true,
            output_path: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    StateChanged(SessionState),
    /// Spool passed the warn fraction of its cap (emitted once).
    CapWarning {
        bytes: u64,
        cap: u64,
    },
    /// `max_duration` reached: recording stopped and will save.
    SafetyStop,
    /// Spool cap reached: recording stopped and will save.
    CapStop,
    /// Capture source went away; the take so far will save.
    SourceLost(String),
    /// Writing the spool failed (overlay or frame): capture was
    /// stopped and the take so far will save.
    SpoolStop(String),
    EncodeProgress {
        frames_done: u64,
        frames_total: u64,
    },
    EncodeFinished(TakeResult),
    EncodeCancelled,
    Error(String),
}

/// A finished (or re-exported) take.
#[derive(Debug, Clone)]
pub struct TakeResult {
    pub gif_path: PathBuf,
    pub spool_path: PathBuf,
    /// Output dimensions (encoder-settings scale applied; a
    /// half-dimensions copy reports half the recorded size).
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
    /// Frames dropped during recording (queue overflow and
    /// size-mismatched frames; limiter replacements are not
    /// counted — the limiter does not report them, and holding the
    /// newest frame is its normal operation, not a loss).
    pub dropped_frames: u64,
    /// Pixel frames selected for the encode, after any thinning
    /// (overlay-only chunks and click-ring splits excluded), so
    /// a thinning re-export reports fewer frames than the take
    /// it came from.
    pub frames: u64,
    pub size_bytes: u64,
    /// Quality preset label. A make-smaller copy (gentle or
    /// half-dimensions) is labelled `Small`, the bottom quality
    /// step; whether its dimensions were halved is read from
    /// `width`/`height` against `region`, never from the label.
    pub quality: Quality,
    /// Configured frame rate (0 when encoding a spool file
    /// directly, where the original setting is unknown).
    pub fps: u32,
    /// Recorded region (source-relative; size is the spool canvas).
    pub region: Region,
    /// Why recording stopped: "user", "safety_stop", "spool_cap",
    /// "source_lost", or "file_encode" for direct spool encodes.
    /// Stable strings for diagnostics / agent front-ends.
    pub stop_reason: String,
}

impl TakeResult {
    /// Machine-readable metadata for this take (JSON object).
    /// Front-ends that are not the result window — diagnostics
    /// today, agent/CLI mode later — report a take through this
    /// instead of scraping human-facing strings. Paths are
    /// included as-is; callers sharing the output decide whether
    /// to redact them.
    pub fn metadata_json(&self) -> String {
        fn esc(s: &str) -> String {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        let quality = match self.quality {
            Quality::Small => "Small",
            Quality::Balanced => "Balanced",
            Quality::Sharp => "Sharp",
        };
        format!(
            "{{\"gif_path\":{},\"spool_path\":{},\"width\":{},\"height\":{},\
             \"duration_ms\":{},\"frames\":{},\"dropped_frames\":{},\
             \"size_bytes\":{},\"quality\":\"{}\",\"fps\":{},\
             \"region\":{{\"x\":{},\"y\":{},\"width\":{},\"height\":{}}},\
             \"stop_reason\":\"{}\"}}",
            esc(&self.gif_path.to_string_lossy()),
            esc(&self.spool_path.to_string_lossy()),
            self.width,
            self.height,
            self.duration.as_millis(),
            self.frames,
            self.dropped_frames,
            self.size_bytes,
            quality,
            self.fps,
            self.region.x,
            self.region.y,
            self.region.width,
            self.region.height,
            self.stop_reason,
        )
    }
}

#[derive(Debug)]
pub enum SessionError {
    InvalidState(String),
    Capture(String),
    Spool(String),
    Encode(String),
    Io(std::io::Error),
    Cancelled,
}

impl SessionError {
    /// Stable machine-readable error code. Human-facing text is
    /// `Display`; codes let diagnostics and future agent/CLI
    /// front-ends branch without parsing messages. Codes are
    /// append-only once shipped.
    pub fn code(&self) -> &'static str {
        match self {
            SessionError::InvalidState(_) => "invalid_state",
            SessionError::Capture(_) => "capture_error",
            SessionError::Spool(_) => "spool_error",
            SessionError::Encode(_) => "encode_error",
            SessionError::Io(_) => "io_error",
            SessionError::Cancelled => "cancelled",
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::InvalidState(m) => write!(f, "invalid session state: {m}"),
            SessionError::Capture(m) => write!(f, "capture error: {m}"),
            SessionError::Spool(m) => write!(f, "spool error: {m}"),
            SessionError::Encode(m) => write!(f, "encode error: {m}"),
            SessionError::Io(e) => write!(f, "io error: {e}"),
            SessionError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for SessionError {
    fn from(e: std::io::Error) -> Self {
        SessionError::Io(e)
    }
}

/// One quality step down: Sharp → Balanced → Small → (no step).
/// Preset ordering only; make-smaller copies no longer step
/// presets (see [`MakeSmallerMode`]), so front-ends should not
/// use this to predict a smaller copy's settings or label.
pub fn quality_step_down(q: Quality) -> Option<Quality> {
    match q {
        Quality::Sharp => Some(Quality::Balanced),
        Quality::Balanced => Some(Quality::Small),
        Quality::Small => None,
    }
}

/// Default folder for finished GIFs: `Pictures/CropLoop` under the
/// user profile (`USERPROFILE` on Windows, `HOME` elsewhere),
/// falling back to `./CropLoop` when neither is set.
pub fn default_save_dir() -> PathBuf {
    let home = if cfg!(target_os = "windows") {
        std::env::var_os("USERPROFILE")
    } else {
        std::env::var_os("HOME")
    };
    match home {
        Some(home) if !home.is_empty() => PathBuf::from(home).join("Pictures").join("CropLoop"),
        _ => PathBuf::from("./CropLoop"),
    }
}

/// Civil date (year, month, day) from days since the Unix epoch
/// (Howard Hinnant's algorithm), so no date crate is needed.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { y + 1 } else { y }, month, day)
}

/// Auto-save file name for a take finishing at `now`:
/// `CropLoop_YYYYMMDD_HHMMSS.gif` in UTC, with a `-1`, `-2`, …
/// suffix when that name is already taken in `dir`. UTC (rather
/// than local time) keeps the name unambiguous and needs no
/// timezone database.
pub fn auto_save_path(dir: &Path, now: SystemTime) -> PathBuf {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let stem = format!("CropLoop_{year:04}{month:02}{day:02}_{hh:02}{mm:02}{ss:02}");
    let first = dir.join(format!("{stem}.gif"));
    if !first.exists() {
        return first;
    }
    for n in 1.. {
        let candidate = dir.join(format!("{stem}-{n}.gif"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("collision suffix search is unbounded")
}

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let n = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// Claim the file name for a make-smaller copy beside
/// `original`: the mode's suffix before the extension
/// (`name-smaller.gif` / `name-half.gif`), then `-1`, `-2`, …
/// when that name is taken. The name is claimed by creating an
/// empty placeholder with `create_new`, so two copies (or a
/// copy and an unrelated file appearing mid-encode) can never
/// land on the same path; the encode's temp-file rename
/// replaces the placeholder on success, and the caller removes
/// it on every other path. The original file is never touched.
pub fn claim_smaller_copy_path(
    original: &Path,
    mode: MakeSmallerMode,
) -> Result<PathBuf, SessionError> {
    let dir = original.parent().unwrap_or_else(|| Path::new(""));
    let stem = original
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "CropLoop".to_string());
    let extension = original
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "gif".to_string());
    let suffix = mode.file_suffix();
    for n in 0.. {
        let name = if n == 0 {
            format!("{stem}{suffix}.{extension}")
        } else {
            format!("{stem}{suffix}-{n}.{extension}")
        };
        let candidate = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_placeholder) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SessionError::Io(e)),
        }
    }
    unreachable!("collision suffix search is unbounded")
}

/// Encode a spool file to a GIF at `out` at a quality preset.
/// Thin wrapper over [`encode_spool_file_with_settings`] with
/// the preset's settings; see there for the contract.
pub fn encode_spool_file(
    spool: &Path,
    out: &Path,
    quality: Quality,
    thin: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<TakeResult, SessionError> {
    encode_spool_file_with_settings(spool, out, quality.settings(), quality, thin, progress)
}

/// Encode a spool file to a GIF at `out` with explicit encoder
/// settings — the settings-aware variant behind make-smaller
/// copies, whose knobs are not a [`Quality`] preset.
/// `quality` is only the label recorded on the result (a
/// make-smaller copy passes [`MakeSmallerMode::quality_label`],
/// always `Small`); `settings` alone govern the encode,
/// including output scale, so the result dimensions follow
/// `settings.scale`, not the label. Callers are responsible for
/// a coherent label/settings pair.
///
/// Delays are quantized from the spool timestamps against the
/// spool's stop clock (or last frame + minimum delay for a
/// recovered spool without one). With `thin`, every other frame is
/// dropped and its delay merged into the kept frame before it, so
/// total duration is preserved. The GIF is written to a temporary
/// file beside `out` and renamed into place only on success, so
/// cancelling (progress returning `false`) or failing never leaves
/// a partial GIF at `out`.
#[allow(clippy::too_many_arguments)]
pub fn encode_spool_file_with_settings(
    spool: &Path,
    out: &Path,
    settings: EncoderSettings,
    quality: Quality,
    thin: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<TakeResult, SessionError> {
    let mut contents = read_spool_file(spool).map_err(|e| SessionError::Spool(e.to_string()))?;
    // Overlay-only chunks carry click metadata, not pixels: they
    // must not enter delay quantization (each would push later
    // frames by the minimum delay), thinning parity, or frame
    // counts. Clicks are collected from every chunk first; the
    // ring is composited into the pixel frame covering its time.
    let clicks = click_highlight::collect_clicks(&contents.frames);
    // Preserve the last recorded timestamp before filtering: a
    // recovered spool without an End chunk falls back to it for
    // the stop clock, and a trailing click overlay may be the
    // latest chunk (a static take whose last event was a click).
    // Dropping it first would truncate the recovered duration
    // to the last pixel frame and lose the click's ring.
    let last_recorded_cs = contents.frames.iter().map(|f| f.pts_cs).max();
    contents.frames.retain(|f| !f.overlay_only);
    if contents.frames.is_empty() {
        return Err(SessionError::Spool("spool contains no frames".to_string()));
    }
    let (width, height) = (contents.header.region.width, contents.header.region.height);

    let pts_secs: Vec<f64> = contents
        .frames
        .iter()
        .map(|f| f.pts_cs as f64 / 100.0)
        .collect();
    let stop_secs = match contents.stop_pts_cs {
        Some(stop_cs) => stop_cs as f64 / 100.0,
        None => {
            let last_cs = last_recorded_cs
                .unwrap_or_else(|| contents.frames[contents.frames.len() - 1].pts_cs);
            last_cs as f64 / 100.0 + f64::from(MIN_DELAY_CS) / 100.0
        }
    };
    let delays = quantize_delays(&pts_secs, stop_secs);
    let total_delay_cs: u64 = delays.iter().map(|&d| u64::from(d)).sum();

    // Select encoder frames, thinning by merging each dropped
    // frame's delay into the kept frame before it. Click rings
    // are composited afterwards from the spool's overlay
    // metadata (all frames, before thinning, so a thinned-away
    // click frame still rings inside the kept frame covering
    // its moment); with no clicks recorded this is a pass-through.
    // Frame buffers are moved out of the spool contents, never
    // cloned: holding the spool and a copy of every selected
    // frame at once would double the encode peak for nothing.
    let frame_count = contents.frames.len();
    let thinning = thin && frame_count > 1;
    let mut selected: Vec<(u64, u32, Vec<u8>)> = Vec::with_capacity(if thinning {
        frame_count.div_ceil(2)
    } else {
        frame_count
    });
    for (i, frame) in contents.frames.into_iter().enumerate() {
        if thinning && i % 2 == 1 {
            // Thinned away; its delay was merged into the kept
            // frame before it, and its buffer drops here.
            continue;
        }
        let mut delay = delays[i];
        if thinning && i + 1 < frame_count {
            delay += delays[i + 1];
        }
        selected.push((frame.pts_cs, delay, frame.bgra));
    }
    let selected_frames = selected.len() as u64;
    let encode_frames = click_highlight::composite_frames(selected, &clicks, width, height);
    let frames_total = encode_frames.len() as u64;

    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp_path = out.with_extension(format!("part-{}.tmp", unique_suffix()));
    let encode_result = (|| -> Result<(), SessionError> {
        let file = std::fs::File::create(&temp_path)?;
        let mut writer = std::io::BufWriter::new(file);
        let mut encoder = DirtyRectEncoder::with_settings(settings);
        let mut adapter = |done: u64| progress(done, frames_total);
        encoder
            .encode(
                encode_frames.into_iter(),
                quality,
                &mut writer,
                &mut adapter,
            )
            .map_err(|e| match e {
                EncodeError::Cancelled => SessionError::Cancelled,
                EncodeError::Io(e) => SessionError::Io(e),
                EncodeError::InvalidInput(m) => SessionError::Encode(m),
            })?;
        writer.flush()?;
        Ok(())
    })();
    if let Err(e) = encode_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&temp_path, out) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(SessionError::Io(e));
    }

    let scale = settings.scale;
    Ok(TakeResult {
        gif_path: out.to_path_buf(),
        spool_path: spool.to_path_buf(),
        width: ((f64::from(width) * scale).round() as u32).max(1),
        height: ((f64::from(height) * scale).round() as u32).max(1),
        duration: Duration::from_millis(total_delay_cs * 10),
        dropped_frames: 0,
        frames: selected_frames,
        size_bytes: std::fs::metadata(out).map(|m| m.len()).unwrap_or(0),
        quality,
        fps: 0,
        region: contents.header.region,
        stop_reason: "file_encode".to_string(),
    })
}

/// A spool left behind by a crash or quit, offered for recovery.
#[derive(Debug, Clone)]
pub struct RecoveryOffer {
    pub spool_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub duration: Duration,
    pub clean_end: bool,
    pub truncated: bool,
    pub size_bytes: u64,
}

/// Scan `dir` for readable `*.clsp` spools with at least one frame.
/// Unreadable files, empty spools and other extensions are skipped;
/// a missing directory yields no offers. Sorted by path.
pub fn scan_recovery(dir: &Path) -> Vec<RecoveryOffer> {
    let mut offers = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return offers;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_spool = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("clsp"));
        if !is_spool {
            continue;
        }
        let Ok(contents) = read_spool_file(&path) else {
            continue;
        };
        let pixel_frames = contents.frames.iter().filter(|f| !f.overlay_only).count();
        if pixel_frames == 0 {
            continue;
        }
        let stop_cs = contents.stop_pts_cs.unwrap_or_else(|| {
            contents.frames[contents.frames.len() - 1].pts_cs + u64::from(MIN_DELAY_CS)
        });
        offers.push(RecoveryOffer {
            width: contents.header.region.width,
            height: contents.header.region.height,
            frames: pixel_frames as u64,
            duration: Duration::from_millis(stop_cs * 10),
            clean_end: contents.clean_end,
            truncated: contents.truncated,
            size_bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            spool_path: path,
        });
    }
    offers.sort_by(|a, b| a.spool_path.cmp(&b.spool_path));
    offers
}

/// The limiter accumulates its tick in f64 seconds, so after a few
/// intervals the tick can sit a hair past a frame that landed
/// exactly on it (0.30000000000000004 vs a 300 ms frame) and the
/// frame would be held and replaced by the next. Offering frames
/// 1 µs "late" — far below a centisecond, so spool timestamps are
/// unaffected — makes on-tick frames emit as intended.
const LIMITER_EPSILON_SECS: f64 = 1e-6;

enum DrainOutcome {
    Ok,
    CapReached,
    /// Spool write failed: capture stopped, take finalized to
    /// Encoding by the drain itself.
    WriteFailed,
}

/// One record session over a capture backend `B`. See the crate
/// docs for the lifecycle. The take's region size is fixed at
/// [`start`](RecordSession::start); the frame may move
/// ([`set_crop`](RecordSession::set_crop)) but never resize.
pub struct RecordSession<B: CaptureBackend> {
    config: SessionConfig,
    backend: B,
    events: Box<dyn FnMut(SessionEvent) + Send>,
    state: SessionState,
    limiter: HoldNewestLimiter<Vec<u8>>,
    queue: VecDeque<(u64, Vec<u8>)>, // (pts_cs, bgra)
    queue_bytes: usize,
    writer: Option<SpoolWriter<std::fs::File>>,
    spool_path: Option<PathBuf>,
    take_region: Option<Region>,
    result: Option<TakeResult>,
    dropped_frames: u64,
    frames_written: u64,
    cap_warned: bool,
    /// Completed paused time, subtracted from backend pts.
    paused_total: Duration,
    /// Backend pts of the last frame seen before pausing; the
    /// pause interval is measured to the last frame seen while
    /// paused, so presentation resumes one frame-step later.
    pause_anchor_pts: Option<Duration>,
    last_raw_pts: Option<Duration>,
    last_presentation: Duration,
    /// Wall-clock presentation tracking. Backend pts only advance
    /// when frames arrive; on a static screen no frames arrive, so
    /// without this a static tail before Stop would be truncated
    /// and the safety stop would never fire. Presentation time is
    /// the max of backend-pts-based and wall-based time.
    started_at: Option<Instant>,
    pause_started_at: Option<Instant>,
    paused_wall_total: Duration,
    stop_reason: String,
    /// Clicks noted while recording, waiting to be written to
    /// the spool as overlay metadata in timestamp order:
    /// `(pts_cs, x, y)` with region-relative coordinates. A
    /// click is flushed just before the first frame at or after
    /// its timestamp (or at finalize), never ahead of a frame
    /// captured before it, so spool timestamps stay monotonic.
    pending_clicks: VecDeque<(u64, i32, i32)>,
    /// Timestamp of the last frame written to the spool; click
    /// overlay timestamps are clamped to at least this.
    last_written_pts_cs: Option<u64>,
    /// Test hook: next overlay write fails with this message.
    #[cfg(test)]
    fail_overlay_write: Option<String>,
}

impl<B: CaptureBackend> RecordSession<B> {
    pub fn new(
        mut config: SessionConfig,
        backend: B,
        events: Box<dyn FnMut(SessionEvent) + Send>,
    ) -> Self {
        if config.fps == 0 {
            config.fps = 10;
        }
        Self {
            limiter: HoldNewestLimiter::new(f64::from(config.fps)),
            config,
            backend,
            events,
            state: SessionState::Idle,
            queue: VecDeque::new(),
            queue_bytes: 0,
            writer: None,
            spool_path: None,
            take_region: None,
            result: None,
            dropped_frames: 0,
            frames_written: 0,
            cap_warned: false,
            paused_total: Duration::ZERO,
            pause_anchor_pts: None,
            last_raw_pts: None,
            last_presentation: Duration::ZERO,
            started_at: None,
            pause_started_at: None,
            paused_wall_total: Duration::ZERO,
            stop_reason: "user".to_string(),
            pending_clicks: VecDeque::new(),
            last_written_pts_cs: None,
            #[cfg(test)]
            fail_overlay_write: None,
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    pub fn spool_path(&self) -> Option<&Path> {
        self.spool_path.as_deref()
    }

    pub fn result(&self) -> Option<&TakeResult> {
        self.result.as_ref()
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// Recorded time so far, excluding paused intervals. Only
    /// meaningful while recording/paused: after Stop the wall
    /// clock keeps running, so callers freeze the value they
    /// display (the finished take carries its own duration).
    pub fn elapsed(&self) -> Duration {
        self.wall_presentation()
    }

    fn emit(&mut self, event: SessionEvent) {
        (self.events)(event);
    }

    fn set_state(&mut self, state: SessionState) {
        self.state = state;
        self.emit(SessionEvent::StateChanged(state));
    }

    fn invalid(&self, action: &str) -> SessionError {
        SessionError::InvalidState(format!("cannot {action} while {:?}", self.state))
    }

    fn wall_presentation(&self) -> Duration {
        let Some(started) = self.started_at else {
            return Duration::ZERO;
        };
        let mut paused = self.paused_wall_total;
        if let Some(pause_start) = self.pause_started_at {
            paused += pause_start.elapsed();
        }
        started.elapsed().saturating_sub(paused)
    }

    /// Advance last_presentation to wall time when the backend
    /// has gone quiet (static screen). Never moves backwards.
    fn advance_to_wall_clock(&mut self) {
        let wall = self.wall_presentation();
        if wall > self.last_presentation {
            self.last_presentation = wall;
        }
    }

    /// Begin recording `region` (source-relative crop; its size is
    /// the spool canvas for the whole take). Idle only.
    pub fn start(&mut self, region: Region) -> Result<(), SessionError> {
        if self.state != SessionState::Idle {
            return Err(self.invalid("start recording"));
        }
        if region.is_empty() {
            return Err(SessionError::InvalidState(
                "cannot start recording an empty region".to_string(),
            ));
        }
        std::fs::create_dir_all(&self.config.spool_dir)?;
        std::fs::create_dir_all(&self.config.save_dir)?;

        // Unique timestamped spool file; create_new semantics via
        // create_spool_file, retrying on a name collision.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut spool_path = None;
        let mut spool_file = None;
        for _ in 0..16 {
            let name = format!(
                "croploop_{}_{:09}_{}.clsp",
                stamp.as_secs(),
                stamp.subsec_nanos(),
                unique_suffix()
            );
            let candidate = self.config.spool_dir.join(name);
            match create_spool_file(&candidate) {
                Ok(file) => {
                    spool_path = Some(candidate);
                    spool_file = Some(file);
                    break;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if !msg.contains("exists") && !msg.contains("Exists") {
                        return Err(SessionError::Spool(msg));
                    }
                }
            }
        }
        let (spool_path, spool_file) = match (spool_path, spool_file) {
            (Some(p), Some(f)) => (p, f),
            _ => {
                return Err(SessionError::Spool(
                    "could not create a unique spool file".to_string(),
                ))
            }
        };
        let writer = SpoolWriter::with_cap_bytes(spool_file, region, self.config.spool_cap_bytes)
            .map_err(|e| {
            let _ = std::fs::remove_file(&spool_path);
            SessionError::Spool(e.to_string())
        })?;

        if let Err(e) = self.backend.start(CaptureConfig {
            crop: region,
            cursor_enabled: self.config.cursor_enabled,
            border: BorderPreference::default(),
        }) {
            drop(writer);
            let _ = std::fs::remove_file(&spool_path);
            let msg = e.to_string();
            self.emit(SessionEvent::Error(msg.clone()));
            return Err(SessionError::Capture(msg));
        }

        self.writer = Some(writer);
        self.spool_path = Some(spool_path);
        self.take_region = Some(region);
        self.result = None;
        self.dropped_frames = 0;
        self.frames_written = 0;
        self.cap_warned = false;
        self.paused_total = Duration::ZERO;
        self.pause_anchor_pts = None;
        self.last_raw_pts = None;
        self.last_presentation = Duration::ZERO;
        self.started_at = Some(Instant::now());
        self.pause_started_at = None;
        self.paused_wall_total = Duration::ZERO;
        self.stop_reason = "user".to_string();
        self.pending_clicks.clear();
        self.last_written_pts_cs = None;
        self.queue.clear();
        self.queue_bytes = 0;
        self.limiter = HoldNewestLimiter::new(f64::from(self.config.fps));
        self.limiter.start(0.0);
        self.set_state(SessionState::Recording);
        Ok(())
    }

    /// Move the capture frame. The size is locked for the take: a
    /// different size is clamped back to the take size, keeping
    /// the new x/y.
    pub fn set_crop(&mut self, region: Region) {
        let region = match self.take_region {
            Some(take) => Region::new(region.x, region.y, take.width, take.height),
            None => region,
        };
        self.backend.set_crop(region);
    }

    /// Note a click at region-relative `(x, y)` for the click
    /// highlight. The front-end owns click detection (Windows:
    /// button polling in the controller loop) and screen-to-region
    /// conversion against the frame's current position; the
    /// session owns timing and storage. The timestamp is
    /// presentation time — paused intervals excluded, exactly
    /// like frame timestamps — so a ring never ages during a
    /// pause. Ignored unless recording with highlights enabled
    /// and the point is inside the take region (a click outside
    /// the rectangle has nothing to highlight).
    pub fn note_click(&mut self, x: i32, y: i32) {
        if self.state != SessionState::Recording || !self.config.click_highlights {
            return;
        }
        let Some(region) = self.take_region else {
            return;
        };
        if x < 0 || y < 0 || x >= region.width as i32 || y >= region.height as i32 {
            return;
        }
        // Wall presentation and backend-pts presentation can skew
        // by a few ms; the later of the two is the click's place
        // on the take timeline (flush clamps against written
        // frames on top of this).
        let presentation = self.wall_presentation().max(self.last_presentation);
        let pts_cs = (presentation.as_secs_f64() * 100.0).round() as u64;
        // Bound the queue against click spam between frames; the
        // oldest pending ring is the least valuable.
        const MAX_PENDING_CLICKS: usize = 256;
        if self.pending_clicks.len() >= MAX_PENDING_CLICKS {
            self.pending_clicks.pop_front();
        }
        self.pending_clicks.push_back((pts_cs, x, y));
    }

    /// Write pending clicks due at or before `up_to_pts_cs` to
    /// the spool as overlay chunks, in timestamp order. Before
    /// the first pixel frame there is no canvas for the reader
    /// to copy, so due clicks stay pending and attach after it
    /// (clamped to its timestamp). A click refused at the spool
    /// cap is dropped — highlights never stop a take.
    fn flush_clicks(&mut self, up_to_pts_cs: u64) -> Result<(), SessionError> {
        while let Some(&(pts_cs, x, y)) = self.pending_clicks.front() {
            if pts_cs > up_to_pts_cs || self.frames_written == 0 {
                break;
            }
            self.pending_clicks.pop_front();
            #[cfg(test)]
            if let Some(message) = self.fail_overlay_write.take() {
                return Err(SessionError::Spool(message));
            }
            let clamped = pts_cs
                .max(self.last_written_pts_cs.unwrap_or(0))
                .min(up_to_pts_cs.max(self.last_written_pts_cs.unwrap_or(0)));
            if let Some(writer) = self.writer.as_mut() {
                writer
                    .write_overlay(
                        clamped,
                        OverlayMetadata {
                            cursor: Some((x, y)),
                            click: true,
                        },
                    )
                    .map_err(|e| SessionError::Spool(e.to_string()))?;
            }
        }
        Ok(())
    }

    fn enqueue(&mut self, emitted: Vec<(f64, Vec<u8>)>) {
        for (pts_secs, bgra) in emitted {
            if self.queue_bytes + bgra.len() > self.config.queue_cap_bytes {
                // Queue full: drop the incoming frame rather than
                // blocking capture or growing without bound. Its
                // timestamp still advanced the timeline, so the
                // next written frame's delay carries the gap.
                self.dropped_frames += 1;
                continue;
            }
            self.queue_bytes += bgra.len();
            let pts_cs = (pts_secs * 100.0).round().max(0.0) as u64;
            self.queue.push_back((pts_cs, bgra));
        }
    }

    fn drain_queue(&mut self) -> Result<DrainOutcome, SessionError> {
        while let Some((pts_cs, bgra)) = self.queue.pop_front() {
            self.queue_bytes -= bgra.len();
            // Clicks due by this frame land in the spool just
            // before it, at their own timestamps. A spool write
            // failure (overlay or frame) stops capture and saves
            // the take so far: continuing would lose frames
            // silently and error on every pump.
            if let Err(e) = self.flush_clicks(pts_cs) {
                return Ok(self.fail_spool_write(e));
            }
            let (outcome, bytes) = {
                let Some(writer) = self.writer.as_mut() else {
                    return Ok(self.fail_spool_write(SessionError::Spool(
                        "spool writer missing while recording".to_string(),
                    )));
                };
                let outcome = match writer.write_frame(pts_cs, &bgra, OverlayMetadata::default()) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        return Ok(self.fail_spool_write(SessionError::Spool(e.to_string())));
                    }
                };
                (outcome, writer.bytes_written())
            };
            match outcome {
                WriteOutcome::Written => {
                    self.frames_written += 1;
                    self.last_written_pts_cs =
                        Some(self.last_written_pts_cs.unwrap_or(0).max(pts_cs));
                }
                WriteOutcome::WrittenWarnCap => {
                    self.frames_written += 1;
                    self.last_written_pts_cs =
                        Some(self.last_written_pts_cs.unwrap_or(0).max(pts_cs));
                    if !self.cap_warned {
                        self.cap_warned = true;
                        let cap = self.config.spool_cap_bytes;
                        self.emit(SessionEvent::CapWarning { bytes, cap });
                    }
                }
                WriteOutcome::CapReached => {
                    // This frame and anything queued behind it are
                    // refused; the spool so far is complete.
                    self.dropped_frames += 1 + self.queue.len() as u64;
                    self.queue.clear();
                    self.queue_bytes = 0;
                    return Ok(DrainOutcome::CapReached);
                }
            }
        }
        Ok(DrainOutcome::Ok)
    }

    /// A spool write failed mid-take: stop capture, finalize the
    /// take so far into Encoding and report it. The current and
    /// queued frames are dropped; pending clicks are cleared so
    /// finalize does not write to the failing spool again.
    fn fail_spool_write(&mut self, error: SessionError) -> DrainOutcome {
        self.dropped_frames += 1 + self.queue.len() as u64;
        self.queue.clear();
        self.queue_bytes = 0;
        self.pending_clicks.clear();
        self.stop_reason = "spool_error".to_string();
        // Finalize stops the backend and lands in Encoding even
        // if the End chunk also fails to write.
        let _ = self.finalize_to_encoding(false);
        self.emit(SessionEvent::SpoolStop(error.to_string()));
        self.emit(SessionEvent::StateChanged(SessionState::Encoding));
        DrainOutcome::WriteFailed
    }

    /// Close the spool and backend, landing in Encoding. Returns
    /// whether the spool cap was hit while flushing. The caller
    /// emits the specific stop event (if any) and StateChanged.
    fn finalize_to_encoding(&mut self, flush_limiter: bool) -> Result<bool, SessionError> {
        // The stop clock is now, not the last frame: a static tail
        // is carried by the final frame's delay (plan §7).
        self.advance_to_wall_clock();
        let mut capped = false;
        if flush_limiter {
            let emitted = self.limiter.flush();
            self.enqueue(emitted);
            capped = matches!(self.drain_queue()?, DrainOutcome::CapReached);
        }
        // Clicks after the last frame (click, then Stop on a
        // static screen) still belong in the take: flush them as
        // overlay chunks before the End chunk. At the cap they
        // are dropped by the writer, never blocking the save.
        if self.state == SessionState::Encoding && self.writer.is_none() {
            // Already finalized by a spool write failure during
            // the drain above; nothing left to flush or finish.
            self.pending_clicks.clear();
            return Ok(capped);
        }
        self.flush_clicks(u64::MAX)?;
        self.pending_clicks.clear();
        let stop_cs = (self.last_presentation.as_secs_f64() * 100.0).round() as u64;
        let finish_result = match self.writer.take() {
            Some(writer) => writer
                .finish(stop_cs)
                .map(|_| ())
                .map_err(|e| SessionError::Spool(e.to_string())),
            None => Ok(()),
        };
        self.backend.stop();
        self.state = SessionState::Encoding;
        finish_result?;
        Ok(capped)
    }

    fn handle_source_lost(&mut self, message: String) -> Result<(), SessionError> {
        let has_frames =
            self.frames_written > 0 || !self.queue.is_empty() || self.limiter.has_held();
        if !has_frames {
            // Nothing recorded: discard the empty spool.
            self.backend.stop();
            drop(self.writer.take());
            if let Some(path) = self.spool_path.take() {
                let _ = std::fs::remove_file(path);
            }
            self.take_region = None;
            self.pending_clicks.clear();
            self.emit(SessionEvent::Error(message.clone()));
            self.set_state(SessionState::Idle);
            return Err(SessionError::Capture(message));
        }
        self.stop_reason = "source_lost".to_string();
        let capped = self.finalize_to_encoding(true)?;
        self.emit(SessionEvent::SourceLost(message));
        if capped {
            self.emit(SessionEvent::CapStop);
        }
        self.emit(SessionEvent::StateChanged(SessionState::Encoding));
        Ok(())
    }

    /// One capture cycle: pull one frame (waiting up to `timeout`)
    /// and process it. A no-op outside Recording/Paused.
    ///
    /// Recording: the frame's pts becomes pause-excluded
    /// presentation time, passes the fps limiter and the
    /// byte-capped queue into the spool. Spool cap, safety duration
    /// and source loss all finalize stop-and-save into Encoding.
    /// Paused: frames are pulled and discarded so the pause
    /// interval can be excluded on resume.
    pub fn pump(&mut self, timeout: Duration) -> Result<(), SessionError> {
        match self.state {
            SessionState::Recording => self.pump_recording(timeout),
            SessionState::Paused => self.pump_paused(timeout),
            _ => Ok(()),
        }
    }

    fn pump_paused(&mut self, timeout: Duration) -> Result<(), SessionError> {
        match self.backend.next_frame(timeout) {
            Ok(Some(frame)) => {
                self.last_raw_pts = Some(match self.last_raw_pts {
                    Some(last) => last.max(frame.pts),
                    None => frame.pts,
                });
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(CaptureError::SourceLost(msg)) => self.handle_source_lost(msg),
            Err(e) => Err(SessionError::Capture(e.to_string())),
        }
    }

    fn pump_recording(&mut self, timeout: Duration) -> Result<(), SessionError> {
        let frame = match self.backend.next_frame(timeout) {
            Ok(frame) => frame,
            Err(CaptureError::SourceLost(msg)) => return self.handle_source_lost(msg),
            Err(e) => return Err(SessionError::Capture(e.to_string())),
        };

        let Some(frame) = frame else {
            // Static-screen tick: no new frame, but time still
            // passes. Advance presentation to wall clock, emit a
            // held frame whose tick has arrived, and enforce the
            // safety stop even though no frames are arriving.
            self.advance_to_wall_clock();
            let emitted = self
                .limiter
                .poll(self.last_presentation.as_secs_f64() + LIMITER_EPSILON_SECS);
            self.enqueue(emitted);
            match self.drain_queue()? {
                DrainOutcome::WriteFailed => return Ok(()),
                DrainOutcome::CapReached => {
                    self.stop_reason = "spool_cap".to_string();
                    self.finalize_to_encoding(false)?;
                    self.emit(SessionEvent::CapStop);
                    self.emit(SessionEvent::StateChanged(SessionState::Encoding));
                }
                DrainOutcome::Ok if self.last_presentation >= self.config.max_duration => {
                    self.stop_reason = "safety_stop".to_string();
                    let capped = self.finalize_to_encoding(true)?;
                    self.emit(SessionEvent::SafetyStop);
                    if capped {
                        self.stop_reason = "spool_cap".to_string();
                        self.emit(SessionEvent::CapStop);
                    }
                    self.emit(SessionEvent::StateChanged(SessionState::Encoding));
                }
                DrainOutcome::Ok => {}
            }
            return Ok(());
        };

        self.last_raw_pts = Some(match self.last_raw_pts {
            Some(last) => last.max(frame.pts),
            None => frame.pts,
        });
        let presentation = frame
            .pts
            .saturating_sub(self.paused_total)
            .max(self.last_presentation);
        self.last_presentation = presentation;

        let take = self.take_region.unwrap_or(frame.region);
        let size_ok = frame.region.width == take.width
            && frame.region.height == take.height
            && frame.bgra.len() == (take.width * take.height * 4) as usize;
        let mut capped = false;
        let mut write_failed = false;
        if size_ok {
            let emitted = self.limiter.offer(
                presentation.as_secs_f64() + LIMITER_EPSILON_SECS,
                frame.bgra,
            );
            self.enqueue(emitted);
            match self.drain_queue()? {
                DrainOutcome::CapReached => capped = true,
                DrainOutcome::WriteFailed => write_failed = true,
                DrainOutcome::Ok => {}
            }
        } else {
            // Crop clamped at a monitor edge: the canvas size is
            // fixed for the take, so skip and count it. The
            // timeline still advanced via last_presentation.
            self.dropped_frames += 1;
        }

        if write_failed {
            return Ok(());
        }
        if capped {
            self.stop_reason = "spool_cap".to_string();
            self.finalize_to_encoding(false)?;
            self.emit(SessionEvent::CapStop);
            self.emit(SessionEvent::StateChanged(SessionState::Encoding));
        } else if presentation >= self.config.max_duration {
            self.stop_reason = "safety_stop".to_string();
            let capped = self.finalize_to_encoding(true)?;
            self.emit(SessionEvent::SafetyStop);
            if capped {
                self.stop_reason = "spool_cap".to_string();
                self.emit(SessionEvent::CapStop);
            }
            self.emit(SessionEvent::StateChanged(SessionState::Encoding));
        }
        Ok(())
    }

    /// Pause recording. Any held frame is flushed to the spool
    /// first so the last change before pausing is kept. If that
    /// flush hits the spool cap, the take finalizes to Encoding
    /// instead (CapStop event).
    pub fn pause(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Recording {
            return Err(self.invalid("pause"));
        }
        self.pause_anchor_pts = self.last_raw_pts;
        let emitted = self.limiter.flush();
        self.enqueue(emitted);
        match self.drain_queue()? {
            DrainOutcome::WriteFailed => return Ok(()),
            DrainOutcome::CapReached => {
                self.stop_reason = "spool_cap".to_string();
                self.finalize_to_encoding(false)?;
                self.emit(SessionEvent::CapStop);
                self.emit(SessionEvent::StateChanged(SessionState::Encoding));
                return Ok(());
            }
            DrainOutcome::Ok => {}
        }
        self.pause_started_at = Some(Instant::now());
        self.set_state(SessionState::Paused);
        Ok(())
    }

    /// Resume recording: the paused interval is excluded from
    /// presentation time and the limiter restarts so the next frame
    /// emits immediately.
    pub fn resume(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Paused {
            return Err(self.invalid("resume"));
        }
        if let (Some(anchor), Some(last)) = (self.pause_anchor_pts, self.last_raw_pts) {
            self.paused_total += last.saturating_sub(anchor);
        }
        self.pause_anchor_pts = None;
        if let Some(pause_start) = self.pause_started_at.take() {
            self.paused_wall_total += pause_start.elapsed();
        }
        self.limiter.start(self.last_presentation.as_secs_f64());
        self.set_state(SessionState::Recording);
        Ok(())
    }

    /// Stop recording and close the spool (Encoding). The stop
    /// clock is the last presentation time, so a static tail is
    /// carried by the final frame's delay.
    pub fn stop(&mut self) -> Result<(), SessionError> {
        if !matches!(self.state, SessionState::Recording | SessionState::Paused) {
            return Err(self.invalid("stop"));
        }
        let capped = self.finalize_to_encoding(true)?;
        if capped {
            self.stop_reason = "spool_cap".to_string();
            self.emit(SessionEvent::CapStop);
        }
        self.emit(SessionEvent::StateChanged(SessionState::Encoding));
        Ok(())
    }

    /// Abandon the recording: stop capture, delete the spool,
    /// back to Idle. Recording/Paused only.
    pub fn cancel_discard(&mut self) -> Result<(), SessionError> {
        if !matches!(self.state, SessionState::Recording | SessionState::Paused) {
            return Err(self.invalid("cancel and discard"));
        }
        self.backend.stop();
        drop(self.writer.take());
        if let Some(path) = self.spool_path.take() {
            let _ = std::fs::remove_file(path);
        }
        self.take_region = None;
        self.pending_clicks.clear();
        self.queue.clear();
        self.queue_bytes = 0;
        self.set_state(SessionState::Idle);
        Ok(())
    }

    /// Set (or clear) the explicit GIF output path used by the
    /// next encode. The ask-first dialog calls this after Stop;
    /// clearing returns to auto-naming in the save folder.
    pub fn set_output_path(&mut self, path: Option<PathBuf>) {
        self.config.output_path = path;
    }

    /// Encode the closed spool to a GIF: the explicit
    /// `output_path` when set, otherwise auto-named in the save
    /// folder. Encoding only. Cancelling (progress returning
    /// `false`) removes the partial GIF, keeps the spool and stays
    /// in Encoding so encode can be retried.
    pub fn encode(
        &mut self,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<TakeResult, SessionError> {
        if self.state != SessionState::Encoding {
            return Err(self.invalid("encode"));
        }
        let spool = self
            .spool_path
            .clone()
            .ok_or_else(|| SessionError::Spool("no spool to encode".to_string()))?;
        let out = match &self.config.output_path {
            Some(path) => path.clone(),
            None => {
                std::fs::create_dir_all(&self.config.save_dir)?;
                auto_save_path(&self.config.save_dir, SystemTime::now())
            }
        };
        let quality = self.config.quality;

        let events = &mut self.events;
        let mut reporting = |done: u64, total: u64| {
            events(SessionEvent::EncodeProgress {
                frames_done: done,
                frames_total: total,
            });
            progress(done, total)
        };
        match encode_spool_file(&spool, &out, quality, false, &mut reporting) {
            Ok(mut result) => {
                result.dropped_frames = self.dropped_frames;
                result.fps = self.config.fps;
                if let Some(region) = self.take_region {
                    result.region = region;
                }
                result.stop_reason = self.stop_reason.clone();
                self.result = Some(result.clone());
                self.state = SessionState::Result;
                self.emit(SessionEvent::EncodeFinished(result.clone()));
                self.emit(SessionEvent::StateChanged(SessionState::Result));
                Ok(result)
            }
            Err(SessionError::Cancelled) => {
                self.emit(SessionEvent::EncodeCancelled);
                Err(SessionError::Cancelled)
            }
            Err(e) => {
                self.emit(SessionEvent::Error(e.to_string()));
                Err(e)
            }
        }
    }

    /// Make a smaller copy of the result in the chosen
    /// [`MakeSmallerMode`], re-encoding from the spool. The copy
    /// is written beside the current GIF (`-smaller` for
    /// [`MakeSmallerMode::Gentle`], `-half` for
    /// [`MakeSmallerMode::HalfDimensions`], collision-safe) and
    /// the original is kept untouched. The copy is adopted as
    /// the current result only when it is strictly smaller;
    /// when it is not, the copy is removed and the current
    /// result is returned unchanged (no `EncodeFinished` event,
    /// so callers can tell "no smaller copy" from a new result
    /// by the unchanged path/size). The adopted copy is
    /// labelled [`Quality::Small`] for both modes; a
    /// half-dimensions copy reports half the recorded
    /// width/height. Cancelling or failing removes the copy
    /// placeholder and leaves the current result in place.
    /// Result only.
    pub fn reexport_smaller(
        &mut self,
        mode: MakeSmallerMode,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<TakeResult, SessionError> {
        if self.state != SessionState::Result {
            return Err(self.invalid("make a smaller copy"));
        }
        let current = self
            .result
            .clone()
            .ok_or_else(|| SessionError::InvalidState("no result to re-export".to_string()))?;
        let copy_path = claim_smaller_copy_path(&current.gif_path, mode)?;
        let events = &mut self.events;
        let mut reporting = |done: u64, total: u64| {
            events(SessionEvent::EncodeProgress {
                frames_done: done,
                frames_total: total,
            });
            progress(done, total)
        };
        let encoded = encode_spool_file_with_settings(
            &current.spool_path,
            &copy_path,
            mode.settings(),
            mode.quality_label(),
            false,
            &mut reporting,
        );
        let mut new_result = match encoded {
            Ok(r) => r,
            Err(SessionError::Cancelled) => {
                let _ = std::fs::remove_file(&copy_path);
                self.emit(SessionEvent::EncodeCancelled);
                return Err(SessionError::Cancelled);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&copy_path);
                self.emit(SessionEvent::Error(e.to_string()));
                return Err(e);
            }
        };
        if new_result.size_bytes >= current.size_bytes {
            // Not smaller: no copy is kept and the current
            // result stands, exactly as returned.
            let _ = std::fs::remove_file(&copy_path);
            return Ok(current);
        }
        new_result.gif_path = copy_path;
        new_result.dropped_frames = self.dropped_frames;
        new_result.fps = current.fps;
        new_result.region = current.region;
        new_result.stop_reason = current.stop_reason.clone();
        self.result = Some(new_result.clone());
        self.emit(SessionEvent::EncodeFinished(new_result.clone()));
        self.emit(SessionEvent::StateChanged(SessionState::Result));
        Ok(new_result)
    }

    /// Delete the take (current GIF if produced, plus spool) and
    /// return to Idle. Encoding/Result only. When the current
    /// result is a make-smaller copy, only the copy is deleted:
    /// the original it was made from is kept, as promised when
    /// the copy was made. Front-ends that want both gone must
    /// delete the original themselves.
    pub fn discard_take(&mut self) -> Result<(), SessionError> {
        if !matches!(self.state, SessionState::Encoding | SessionState::Result) {
            return Err(self.invalid("discard take"));
        }
        if let Some(result) = self.result.take() {
            let _ = std::fs::remove_file(&result.gif_path);
        }
        if let Some(path) = self.spool_path.take() {
            let _ = std::fs::remove_file(path);
        }
        self.take_region = None;
        self.set_state(SessionState::Idle);
        Ok(())
    }
}
