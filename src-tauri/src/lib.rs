//! CropLoop app shell (beta.4: floating toolbar + selection
//! rectangle, result / gear expanded from the toolbar).
//!
//! Architecture: capture is native — the selection rectangle and
//! floating toolbar come from the frame crate and no webview
//! exists in the capture path. Launch goes straight to the
//! rectangle + toolbar (restored region, or the dimmed
//! drag-select overlay when there is none; the first-run welcome
//! is a prompt strip above the toolbar, not a window). Tauri is
//! used only for one lazy borderless panel (label `main`)
//! hosting the result after Stop and the gear sections
//! (settings / help / diagnostics / recovery). The panel is
//! attached to the floating toolbar — stable width of the full
//! toolbar row, anchored to the row as currently displayed
//! (current morph width, welcome/toast strip above it included),
//! growing upward (or downward near the top edge) with a short
//! height animation —
//! and destroyed on collapse, never hidden, so collapsing it
//! returns its RAM. True embedding in the native toolbar window
//! would need the frame crate to host a webview as a child
//! window; an attached borderless panel keeps the capture path
//! webview-free and the installer/RAM budgets unchanged. `RunEvent::ExitRequested` is prevented while the
//! frame is alive, so destroying the webview never kills the
//! recorder; the toolbar close (or Esc at startup) quits,
//! preserving every take guard below.
//!
//! Toolbar intents arrive as `FrameEvent`s: quick settings
//! (mode/preset/fps/quality/cursor/delay) persist through the
//! definitive save paths before they are acknowledged, and a
//! failed save reverts the toolbar display. Delayed start is
//! owned by the frame (countdown there, then `Record`); the app
//! never delays again. Record/Pause/Resume are optimistic in the
//! frame and corrected here on rejection (an unsaved spool-only
//! take rejects Record with a toast and an Idle toolbar);
//! Stop and encoding Cancel are not optimistic — this app
//! answers with `set_toolbar_state(Encoding)` (or the settled
//! state) and pushes encoding progress to the toolbar. While
//! recording, elapsed seconds and a predicted-final size
//! estimate are pushed to the toolbar/rectangle about once a
//! second.
//!
//! Persisted shell state the session settings format does not
//! carry (region, toolbar position, capture mode, delayed
//! start) lives in an app-side JSON sidecar next to
//! `settings.json` (`shell-state.json`, tolerant parse, atomic
//! write); the settings file format itself is unchanged.
//!
//! UI state lives in the shared snapshot (see `UiStateInfo`): the
//! frontend renders from a full state fetch on load plus
//! `ui-state-changed` payloads, so a terminal encode state
//! (ready / cancelled / failed) can never be lost because an
//! event fired before a fresh webview registered its listeners.
//! All window creation/destruction is queued on the main thread
//! in controller order, so a destroy can never land after a
//! later show and remove the window the show meant to present.
//!
//! Threads:
//! - **Main (Tauri)** — event loop; creates the single `main`
//!   window lazily and applies queued show/destroy operations.
//! - **Frame thread** (Windows) — owns the `!Send` native
//!   `FrameWindow` (rectangle, toolbar, overlay), forwards
//!   `FrameEvent` intents to the controller, runs the Win32
//!   message loop. Driven back via the cloneable `Send`
//!   `FrameHandle` (PostMessageW + command queue).
//! - **Controller thread** — owns `Settings`, the shell sidecar,
//!   the `RecordSession<WgcBackend>` while a take exists, the
//!   frame handle and hotkey registration. While
//!   recording/paused it loops on `recv_timeout(16ms)` and calls
//!   `session.pump(16ms)`; frame intents, hotkeys, session
//!   events and Tauri commands all arrive on its one channel, so
//!   session state is never touched from two threads.
//! - **Encode worker** — on Stop the session is moved into a
//!   worker thread for the blocking encode (progress + cancel
//!   via `Arc<AtomicBool>`, progress also pushed to the
//!   toolbar), then handed back to the controller.
//! - **Hotkey thread** (Windows, recording only) —
//!   `RegisterHotKey` for the configured pause/stop hotkeys;
//!   unregistered on stop/cancel so the keys are free the rest
//!   of the time.
//!
//! Single instance (Windows): a named mutex; a second process
//! posts `croploop_frame::WM_APP_SHOW` to the `CropLoopFrame`
//! window and exits, raising the rectangle + toolbar (also while
//! recording, where the toolbar is the stop UI); relaunch with
//! `--settings` additionally expands the gear panel.
//!
//! Recovery: at startup the spool cache dir is scanned; leftover
//! spools are announced by a toolbar toast and offered in the
//! gear panel (`get_recovery` / `recover_take` /
//! `discard_recovery`) instead of being silently deleted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use croploop_capture::{BorderStatus, CaptureBackend};
use croploop_core::Region;
use croploop_encode::Quality;
use croploop_frame::{
    clamp_toolbar_position, select_toolbar_work_area, toolbar_layout_fitted,
    toolbar_top_strip_height, CaptureMode, FrameConfig, FrameEvent, FrameHandle, FrameIntent,
    FrameMetrics, FrameState, QualityChoice, ToolbarDisplay, ToolbarSettings, ToolbarState,
};
use croploop_session::{
    auto_save_path, claim_smaller_copy_path, config_dir, default_save_dir, encode_spool_file,
    encode_spool_file_with_settings, parse_hotkey, scan_recovery, settings_path, MakeSmallerMode,
    RecordSession, RecoveryOffer, SessionConfig, SessionEvent, SessionState, Settings, TakeResult,
};
use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, State, WebviewUrl,
    WebviewWindowBuilder,
};

/// Capture backend for the controller's session. Windows uses
/// Windows Graphics Capture; other platforms get the synthetic
/// backend so the app (result / gear panel, recovery) still
/// compiles and runs — recording intents never arrive there because
/// there is no native frame yet.
#[cfg(windows)]
type Backend = croploop_capture::WgcBackend;
#[cfg(not(windows))]
type Backend = croploop_capture::SyntheticBackend;

fn new_backend() -> Backend {
    #[cfg(windows)]
    {
        croploop_capture::WgcBackend::new()
    }
    #[cfg(not(windows))]
    {
        croploop_capture::SyntheticBackend::new(croploop_capture::SyntheticConfig::default())
    }
}

// ---------------------------------------------------------------------------
// IPC payloads (frontend is written against these exact shapes)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultInfo {
    pub gif_path: String,
    pub spool_path: String,
    pub width: u32,
    pub height: u32,
    /// Recorded region size before any output scaling, so the
    /// card can label half-dimension copies honestly.
    pub source_width: u32,
    pub source_height: u32,
    pub duration_ms: u64,
    pub dropped_frames: u64,
    pub frames: u64,
    pub size_bytes: u64,
    /// "Small" | "Balanced" | "Sharp"
    pub quality: String,
    /// Make-smaller mode that produced this exact GIF, when it
    /// is an adopted smaller copy: `"gentle"` (same dimensions,
    /// fixed settings — running it again cannot shrink this
    /// copy, so the card must not offer it again) or `"half"`.
    /// `None` for an original encode. Recorded by the backend
    /// (see `SmallerCopyInfo`), never inferred in the webview
    /// from the quality label, which both copies share with a
    /// Small original.
    pub smaller_mode: Option<SmallerModeInfo>,
}

/// A make-smaller mode as the frontend names it (`gentle` /
/// `half`), for `ResultInfo::smaller_mode` and
/// `SmallerCopyInfo::mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SmallerModeInfo {
    Gentle,
    Half,
}

impl From<MakeSmallerMode> for SmallerModeInfo {
    fn from(mode: MakeSmallerMode) -> Self {
        match mode {
            MakeSmallerMode::Gentle => SmallerModeInfo::Gentle,
            MakeSmallerMode::HalfDimensions => SmallerModeInfo::Half,
        }
    }
}

/// Identity of the GIF a make-smaller copy started from, kept
/// outside the webview so the copy's outcome survives the
/// panel being destroyed for the encode (the normal
/// toolbar-only path) and can be restored into the fresh
/// result card that appears when the encode settles.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmallerCopyBaseline {
    pub gif_path: String,
    pub spool_path: String,
    pub quality: String,
    pub size_bytes: u64,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
}

impl From<&ResultInfo> for SmallerCopyBaseline {
    fn from(result: &ResultInfo) -> Self {
        Self {
            gif_path: result.gif_path.clone(),
            spool_path: result.spool_path.clone(),
            quality: result.quality.clone(),
            size_bytes: result.size_bytes,
            frames: result.frames,
            width: result.width,
            height: result.height,
        }
    }
}

/// Where a make-smaller copy stands. `Pending` while its
/// encode runs; the settled variants are the outcome the
/// result card explains (and, for `NotSmaller` / `Larger`,
/// the mode it stops offering for that exact GIF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SmallerCopyStatus {
    Pending,
    Smaller,
    NotSmaller,
    Larger,
}

/// Pending / settled make-smaller copy, held in the snapshot
/// (outside the webview) from dispatch until the take it
/// belongs to is superseded or discarded. `seq` increases on
/// every dispatch so a webview can apply each outcome once
/// while a recreated panel still restores it on load.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmallerCopyInfo {
    pub seq: u64,
    pub mode: SmallerModeInfo,
    pub status: SmallerCopyStatus,
    pub baseline: SmallerCopyBaseline,
}

/// Outcome of a settled smaller copy against its baseline, or
/// `None` when the settled result is not from the baseline's
/// recording at all (a different take — never settle a copy
/// against a GIF it did not start from).
fn smaller_copy_outcome(
    baseline: &SmallerCopyBaseline,
    result: &ResultInfo,
) -> Option<SmallerCopyStatus> {
    if result.spool_path != baseline.spool_path {
        None
    } else if result.size_bytes < baseline.size_bytes {
        Some(SmallerCopyStatus::Smaller)
    } else if result.size_bytes == baseline.size_bytes {
        Some(SmallerCopyStatus::NotSmaller)
    } else {
        Some(SmallerCopyStatus::Larger)
    }
}

/// Producing mode to record on a settled copy's result: the
/// copy's own mode when it was adopted (strictly smaller);
/// otherwise the mode that produced the GIF that remains
/// current (`previous_mode`, e.g. a gentle copy whose half
/// attempt did not shrink it — gentle must stay unoffered).
fn settled_smaller_mode(
    pending: &SmallerCopyInfo,
    previous_mode: Option<SmallerModeInfo>,
    result: &ResultInfo,
) -> Option<(SmallerCopyStatus, Option<SmallerModeInfo>)> {
    let outcome = smaller_copy_outcome(&pending.baseline, result)?;
    let mode = if outcome == SmallerCopyStatus::Smaller {
        Some(pending.mode)
    } else {
        previous_mode
    };
    Some((outcome, mode))
}

/// Unsaved gear-sheet hotkey edits, reported by the webview
/// and held in the snapshot — never persisted, never applied
/// implicitly — so destroying the panel (encoding, collapse)
/// cannot silently discard them: a recreated panel restores
/// them as unsaved changes until they are saved or edited
/// back to the saved values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDraftInfo {
    pub pause_hotkey: String,
    pub stop_hotkey: String,
}

impl SettingsDraftInfo {
    /// Whether this draft is exactly the hotkeys now saved, in
    /// which case it is no longer unsaved work to restore.
    fn matches_saved(&self, pause_hotkey: &str, stop_hotkey: &str) -> bool {
        self.pause_hotkey.trim() == pause_hotkey && self.stop_hotkey.trim() == stop_hotkey
    }
}

impl From<&TakeResult> for ResultInfo {
    fn from(t: &TakeResult) -> Self {
        Self {
            gif_path: t.gif_path.to_string_lossy().into_owned(),
            spool_path: t.spool_path.to_string_lossy().into_owned(),
            width: t.width,
            height: t.height,
            source_width: t.region.width,
            source_height: t.region.height,
            duration_ms: t.duration.as_millis() as u64,
            dropped_frames: t.dropped_frames,
            frames: t.frames,
            size_bytes: t.size_bytes,
            quality: quality_name(t.quality).to_string(),
            // Only the controller knows whether this result is
            // an adopted smaller copy (see `on_encode_done`);
            // a plain take conversion is an original.
            smaller_mode: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EncodeStateInfo {
    pub encoding: bool,
    pub frames_done: u64,
    pub frames_total: u64,
    pub result: Option<ResultInfo>,
    pub status: EncodeStatus,
    pub error: Option<String>,
    pub can_retry: bool,
}

/// Views hosted by the single lazy expanded panel (result /
/// gear sections). The backend requests a
/// view (with a sequence number, so a fresh webview applies the
/// latest request from its initial state fetch); the frontend
/// reports the view the user actually navigated to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiView {
    Welcome,
    Settings,
    Help,
    Diagnostics,
    Result,
    Recovery,
}

impl UiView {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "welcome" => Some(Self::Welcome),
            "settings" => Some(Self::Settings),
            "help" => Some(Self::Help),
            "diagnostics" => Some(Self::Diagnostics),
            "result" => Some(Self::Result),
            "recovery" => Some(Self::Recovery),
            _ => None,
        }
    }
}

/// Terminal encode states are part of the snapshot, not only of
/// one-shot events: a window created after Stop must be able to
/// render cancelled/failed (with Retry) from its first fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EncodeStatus {
    Idle,
    Encoding,
    Cancelled,
    Failed,
    Ready,
}

/// Whether Retry encode is meaningful: a cancelled/failed encode
/// with its spool still on disk and no finished GIF to fall back
/// on (re-export covers the finished case).
fn derive_can_retry(status: EncodeStatus, has_spool: bool, has_result: bool) -> bool {
    matches!(status, EncodeStatus::Cancelled | EncodeStatus::Failed) && has_spool && !has_result
}

/// Whether starting a new recording would throw away a take that
/// exists only as a spool (encode cancelled/failed, or a save
/// dialogue cancelled on Stop/Retry/recovery): no GIF was ever
/// written, so discarding is unrecoverable. Record must reject
/// in this state — including a Record intent queued behind a
/// modal save dialogue and only processed after it was
/// cancelled, when the phase guard no longer applies. Explicit
/// Done / Record again / Delete remain the discard paths, and a
/// finished GIF (`has_result`) may be superseded freely.
fn record_would_discard_unsaved_take(has_spool: bool, has_result: bool) -> bool {
    has_spool && !has_result
}

/// Whether recovering a spool would throw away a different
/// unsaved take. Recovery replaces the take currently shown
/// (discarding its spool), so while another take exists only as
/// a spool — encode cancelled/failed, or a save dialogue
/// cancelled — recovering a second spool would delete/orphan
/// that take's only copy. Reject recovery in that state; the
/// offer stays listed. Recovering the unsaved take's own spool
/// is the retry path and stays allowed, as does superseding a
/// finished GIF.
fn recovery_would_discard_unsaved_take(
    has_spool: bool,
    has_result: bool,
    target_is_current_spool: bool,
) -> bool {
    record_would_discard_unsaved_take(has_spool, has_result) && !target_is_current_spool
}

/// Path equality tolerant of non-canonical spellings (the
/// current take's spool may be stored uncanonicalised while a
/// recovery target is validated/canonicalised).
fn same_spool_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Which view a startup window (if any) should show. With a
/// frame, launch goes straight to the rectangle + toolbar: the
/// welcome is the toolbar prompt strip and recovery offers wait
/// in the gear panel (announced by a toolbar toast), so no
/// webview exists at startup. Only `--settings` / no-frame
/// opens the gear panel.
fn startup_view(want_frame: bool) -> Option<UiView> {
    if want_frame {
        None
    } else {
        Some(UiView::Settings)
    }
}

// ---------------------------------------------------------------------------
// Shell sidecar: region / toolbar position / capture mode / delayed
// start. The session settings format does not carry these and must
// stay backward-compatible, so they live in `shell-state.json` next
// to `settings.json`. Tolerant parse (missing/corrupt/mistyped
// fields fall back to defaults, so it can never block startup) and
// atomic write, mirroring the settings file.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShellState {
    /// Last frame-confirmed region, restored on launch. `None`
    /// starts the dimmed drag-select overlay instead.
    region: Option<Region>,
    /// Remembered toolbar top-left (physical px).
    toolbar_position: Option<(i32, i32)>,
    mode: CaptureMode,
    delay_secs: u32,
}

impl Default for ShellState {
    fn default() -> Self {
        Self {
            region: None,
            toolbar_position: None,
            mode: CaptureMode::Region,
            delay_secs: 0,
        }
    }
}

fn capture_mode_name(mode: CaptureMode) -> &'static str {
    match mode {
        CaptureMode::Region => "region",
        CaptureMode::Window => "window",
        CaptureMode::FullScreen => "fullScreen",
    }
}

fn parse_capture_mode(text: &str) -> Option<CaptureMode> {
    match text {
        "region" => Some(CaptureMode::Region),
        "window" => Some(CaptureMode::Window),
        "fullScreen" => Some(CaptureMode::FullScreen),
        _ => None,
    }
}

fn quality_choice(quality: Quality) -> QualityChoice {
    match quality {
        Quality::Small => QualityChoice::Small,
        Quality::Balanced => QualityChoice::Balanced,
        Quality::Sharp => QualityChoice::Sharp,
    }
}

fn quality_from_choice(choice: QualityChoice) -> Quality {
    match choice {
        QualityChoice::Small => Quality::Small,
        QualityChoice::Balanced => Quality::Balanced,
        QualityChoice::Sharp => Quality::Sharp,
    }
}

/// Toolbar quick settings seeded from persisted settings + shell
/// state. The frame normalises fps/delay to its offered options.
fn toolbar_settings(settings: &Settings, shell: &ShellState) -> ToolbarSettings {
    ToolbarSettings {
        // A mode with no region to restore would strand the
        // drag-select overlay under a misleading mode label.
        mode: if shell.region.is_some() {
            shell.mode
        } else {
            CaptureMode::Region
        },
        fps: settings.fps,
        quality: quality_choice(settings.quality),
        cursor: settings.cursor_enabled,
        delay_secs: shell.delay_secs,
    }
    .normalised()
}

impl ShellState {
    fn to_json(self) -> String {
        let region = self.region.map(|r| {
            serde_json::json!({
                "x": r.x, "y": r.y, "width": r.width, "height": r.height,
            })
        });
        let toolbar_position = self
            .toolbar_position
            .map(|(x, y)| serde_json::json!({ "x": x, "y": y }));
        serde_json::json!({
            "version": 1,
            "region": region,
            "toolbarPosition": toolbar_position,
            "mode": capture_mode_name(self.mode),
            "delaySecs": self.delay_secs,
        })
        .to_string()
    }

    /// Tolerant parse: anything unusable falls back to defaults
    /// field by field. A region outside plausible monitor bounds
    /// is dropped (fresh drag-select) rather than restored
    /// off-screen; the frame clamps a restored region to its
    /// monitor on top of this.
    fn from_json(text: &str) -> ShellState {
        let mut shell = ShellState::default();
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return shell;
        };
        let Some(object) = value.as_object() else {
            return shell;
        };
        let int = |value: Option<&serde_json::Value>| {
            value
                .and_then(|v| v.as_i64())
                .and_then(|n| i32::try_from(n).ok())
        };
        if let Some(region) = object.get("region").and_then(|v| v.as_object()) {
            let parsed = (
                int(region.get("x")),
                int(region.get("y")),
                int(region.get("width")),
                int(region.get("height")),
            );
            if let (Some(x), Some(y), Some(width), Some(height)) = parsed {
                if width > 0
                    && height > 0
                    && validate_region_size(width as u32, height as u32).is_ok()
                    && x.unsigned_abs() <= 100_000
                    && y.unsigned_abs() <= 100_000
                {
                    shell.region = Some(Region::new(x, y, width as u32, height as u32));
                }
            }
        }
        if let Some(position) = object.get("toolbarPosition").and_then(|v| v.as_object()) {
            if let (Some(x), Some(y)) = (int(position.get("x")), int(position.get("y"))) {
                if x.unsigned_abs() <= 100_000 && y.unsigned_abs() <= 100_000 {
                    shell.toolbar_position = Some((x, y));
                }
            }
        }
        if let Some(mode) = object
            .get("mode")
            .and_then(|v| v.as_str())
            .and_then(parse_capture_mode)
        {
            shell.mode = mode;
        }
        if let Some(delay) = object.get("delaySecs").and_then(|v| v.as_u64()) {
            shell.delay_secs =
                croploop_frame::normalise_delay(delay.min(u64::from(u32::MAX)) as u32);
        }
        shell
    }

    fn load(path: &Path) -> ShellState {
        std::fs::read_to_string(path)
            .map(|text| ShellState::from_json(&text))
            .unwrap_or_default()
    }

    /// Atomic via temp file + rename, like the settings file.
    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let temp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&temp, self.to_json())?;
        if let Err(e) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        Ok(())
    }
}

/// `config_dir()/shell-state.json`, when a config dir is known.
fn shell_state_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("shell-state.json"))
}

/// Encoding progress as a 0.0–1.0 fraction for the toolbar, or
/// `None` (indeterminate) until a frame total is known.
fn encode_progress_fraction(frames_done: u64, frames_total: u64) -> Option<f32> {
    if frames_total == 0 {
        None
    } else {
        Some((frames_done as f32 / frames_total as f32).clamp(0.0, 1.0))
    }
}

/// What collapsing the panel (Esc / collapse button) means.
/// Encoding progress + Cancel live on the toolbar only
/// (beta.6: the big panel duplicating them was the bug), so
/// with a live frame collapsing during encoding just destroys
/// the webview; only with no frame to show progress on does
/// the panel stay. With a frame to fall back to, collapsing
/// only destroys the webview and the take stays available on
/// reopen; with no frame, collapsing quits. Collapsing never
/// discards a take in any branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    KeepForEncoding,
    DestroyWindow,
    Quit,
}

/// Whether a live toolbar exists to carry encoding progress
/// and Cancel. Exposed in the UI state (`toolbarAvailable`)
/// so the panel only renders its own progress + Cancel when
/// there is no toolbar to point at (result card left open
/// after the shell closed, `--settings` recovery); with a
/// live toolbar, encoding stays toolbar-only.
fn toolbar_available(frame_alive: bool, frame_closing: bool) -> bool {
    frame_alive && !frame_closing
}

/// What starting an encode does to an expanded panel.
/// Encoding is toolbar-only, so with a live toolbar a panel
/// showing the result/welcome is destroyed and nothing opens;
/// a gear panel (settings / help / diagnostics / recovery) is
/// kept instead — destroying it would discard unsaved
/// settings edits, exactly as recording-start already avoids.
/// With no live toolbar the panel is the only progress /
/// Cancel surface: an open gear panel is likewise kept (the
/// panel shows progress above whichever section is open, so
/// drafts survive), while a result/welcome panel — or no
/// panel — goes to the result view carrying that progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BeginEncodingPanel {
    Destroy,
    Keep,
    ShowResult,
}

fn begin_encoding_panel(
    toolbar_available: bool,
    window_open: bool,
    current_view: UiView,
) -> BeginEncodingPanel {
    let gear_view = matches!(
        current_view,
        UiView::Settings | UiView::Help | UiView::Diagnostics | UiView::Recovery
    );
    if window_open && gear_view {
        BeginEncodingPanel::Keep
    } else if toolbar_available {
        if window_open {
            BeginEncodingPanel::Destroy
        } else {
            BeginEncodingPanel::Keep
        }
    } else {
        BeginEncodingPanel::ShowResult
    }
}

fn close_action(encoding: bool, frame_alive: bool, quit_after_close: bool) -> CloseAction {
    if encoding && !frame_alive {
        CloseAction::KeepForEncoding
    } else if frame_alive && (encoding || !quit_after_close) {
        CloseAction::DestroyWindow
    } else {
        CloseAction::Quit
    }
}

/// Full UI state: everything the expanded panel renders from.
/// Sent on load (`get_ui_state`) and on every change
/// (`ui-state-changed`), so events are an optimisation, never
/// the only copy of a state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiStateInfo {
    pub version: &'static str,
    /// Monotonic state version; the frontend ignores payloads
    /// older than the last one applied (fetch/event reordering).
    pub state_seq: u64,
    /// Backend-requested view; applied when `view_seq` advances.
    pub view: UiView,
    pub view_seq: u64,
    /// "idle" | "recording" | "paused" | "encoding" | "result"
    pub phase: String,
    pub encode_status: EncodeStatus,
    pub encoding: bool,
    pub frames_done: u64,
    pub frames_total: u64,
    pub result: Option<ResultInfo>,
    pub encode_error: Option<String>,
    pub can_retry: bool,
    pub settings: SettingsInfo,
    pub recovery: Vec<RecoveryInfo>,
    pub hotkey_error: Option<String>,
    pub recent_errors: Vec<String>,
    /// Recorded time (paused intervals excluded), live while
    /// recording/paused and frozen at the take duration after
    /// Stop. Drives the result-card clock.
    pub elapsed_ms: u64,
    /// Frame-confirmed region size, for the resolution preset
    /// dropdown and size warnings. A requested preset size only
    /// appears here once the frame applies/clamps it and reports
    /// `RegionChanged`; until then this keeps the previous
    /// confirmed size. 0×0 when no frame has reported yet (e.g.
    /// `--settings` with no frame in this process).
    pub region_width: u32,
    pub region_height: u32,
    /// Whether a live toolbar exists (see `toolbar_available`).
    /// False means the panel is the only surface, so it renders
    /// encoding progress + Cancel itself instead of pointing at
    /// a toolbar that is not there.
    pub toolbar_available: bool,
    /// Pending / settled make-smaller copy (see
    /// `SmallerCopyInfo`), restored by a recreated panel.
    pub smaller_copy: Option<SmallerCopyInfo>,
    /// Unsaved hotkey edits to restore as unsaved changes
    /// (see `SettingsDraftInfo`); never applied implicitly.
    pub settings_draft: Option<SettingsDraftInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsInfo {
    pub fps: u32,
    pub quality: String,
    pub cursor_enabled: bool,
    pub click_highlights: bool,
    pub save_dir: Option<String>,
    pub pause_hotkey: String,
    pub stop_hotkey: String,
    pub ask_first: bool,
    pub onboarding_seen: bool,
}

impl From<&Settings> for SettingsInfo {
    fn from(s: &Settings) -> Self {
        Self {
            fps: s.fps,
            quality: quality_name(s.quality).to_string(),
            cursor_enabled: s.cursor_enabled,
            click_highlights: s.click_highlights,
            save_dir: s
                .save_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            pause_hotkey: s.pause_hotkey.clone(),
            stop_hotkey: s.stop_hotkey.clone(),
            ask_first: s.ask_first,
            onboarding_seen: s.onboarding_seen,
        }
    }
}

/// A field-scoped settings change: only the fields present are
/// applied, merged by the controller into its current settings
/// at the moment the change is processed. Writers never submit a
/// whole record built from a possibly stale base, so a gear-sheet
/// save (save folder / ask-first / hotkeys) cannot revert a newer
/// toolbar choice (fps / quality / cursor), or vice versa —
/// whichever order the two writers' changes arrive in, each one
/// touches only its own fields. `onboarding_seen` is not
/// patchable here; `set_onboarding_seen` owns it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub cursor_enabled: Option<bool>,
    #[serde(default)]
    pub click_highlights: Option<bool>,
    /// Outer `None`: field absent, keep the current folder.
    /// `Some(None)`: explicit JSON null, clear back to the
    /// default folder. `Some(Some(dir))`: set the folder.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub save_dir: Option<Option<String>>,
    #[serde(default)]
    pub pause_hotkey: Option<String>,
    #[serde(default)]
    pub stop_hotkey: Option<String>,
    #[serde(default)]
    pub ask_first: Option<bool>,
}

/// Deserialize a present field as `Some(value)`, so an explicit
/// JSON null stays distinguishable from an absent field (which
/// `#[serde(default)]` fills with `None`).
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// The gear panel's view of a settings patch: only the fields
/// that surface owns (save folder, ask-first, click highlights,
/// hotkeys). The
/// toolbar's fps/quality/cursor are not deserialisable here at
/// all (`deny_unknown_fields`), so a gear-sheet save built on a
/// stale snapshot cannot carry — let alone revert — a newer
/// toolbar choice. The native toolbar writer builds a
/// `SettingsPatch` directly in the controller instead.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GearSettingsPatch {
    /// As on `SettingsPatch`: absent keeps, explicit null clears.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub save_dir: Option<Option<String>>,
    #[serde(default)]
    pub pause_hotkey: Option<String>,
    #[serde(default)]
    pub stop_hotkey: Option<String>,
    #[serde(default)]
    pub ask_first: Option<bool>,
    #[serde(default)]
    pub click_highlights: Option<bool>,
}

impl From<GearSettingsPatch> for SettingsPatch {
    fn from(patch: GearSettingsPatch) -> Self {
        Self {
            save_dir: patch.save_dir,
            pause_hotkey: patch.pause_hotkey,
            stop_hotkey: patch.stop_hotkey,
            ask_first: patch.ask_first,
            click_highlights: patch.click_highlights,
            ..Self::default()
        }
    }
}

impl SettingsPatch {
    /// Apply only the fields this patch carries onto `info`
    /// (the controller's current settings); every other field
    /// keeps its current value.
    fn apply_to(&self, info: &mut SettingsInfo) {
        if let Some(fps) = self.fps {
            info.fps = fps;
        }
        if let Some(quality) = &self.quality {
            info.quality = quality.clone();
        }
        if let Some(cursor_enabled) = self.cursor_enabled {
            info.cursor_enabled = cursor_enabled;
        }
        if let Some(save_dir) = &self.save_dir {
            info.save_dir = save_dir.clone();
        }
        if let Some(pause_hotkey) = &self.pause_hotkey {
            info.pause_hotkey = pause_hotkey.clone();
        }
        if let Some(stop_hotkey) = &self.stop_hotkey {
            info.stop_hotkey = stop_hotkey.clone();
        }
        if let Some(ask_first) = self.ask_first {
            info.ask_first = ask_first;
        }
        if let Some(click_highlights) = self.click_highlights {
            info.click_highlights = click_highlights;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryInfo {
    pub spool_path: String,
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub duration_ms: u64,
    pub clean_end: bool,
    pub truncated: bool,
    pub size_bytes: u64,
}

impl From<&RecoveryOffer> for RecoveryInfo {
    fn from(o: &RecoveryOffer) -> Self {
        Self {
            spool_path: o.spool_path.to_string_lossy().into_owned(),
            width: o.width,
            height: o.height,
            frames: o.frames,
            duration_ms: o.duration.as_millis() as u64,
            clean_end: o.clean_end,
            truncated: o.truncated,
            size_bytes: o.size_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EncodeProgressPayload {
    frames_done: u64,
    frames_total: u64,
}

fn quality_name(q: Quality) -> &'static str {
    match q {
        Quality::Small => "Small",
        Quality::Balanced => "Balanced",
        Quality::Sharp => "Sharp",
    }
}

fn parse_quality(s: &str) -> Option<Quality> {
    match s.to_ascii_lowercase().as_str() {
        "small" => Some(Quality::Small),
        "balanced" => Some(Quality::Balanced),
        "sharp" => Some(Quality::Sharp),
        _ => None,
    }
}

fn border_status_text(status: BorderStatus) -> &'static str {
    match status {
        BorderStatus::NotRequested => "not requested",
        BorderStatus::Removed => "removed (consent granted)",
        BorderStatus::ConsentDenied => "shown (consent denied by user)",
        BorderStatus::NotDeclaredByApp => {
            "shown (borderless capability not declared; expected for unpackaged builds)"
        }
        BorderStatus::DeniedBySystem => "shown (denied by system policy)",
        BorderStatus::Unavailable => "shown (consent prompt unavailable or timed out)",
        BorderStatus::Unsupported => "shown (Windows build has no border API)",
    }
}

// ---------------------------------------------------------------------------
// Shared snapshot: what Tauri commands read. The controller (and the
// encode worker, for progress) write it; commands never touch the
// session directly.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Snapshot {
    result: Option<ResultInfo>,
    encoding: bool,
    encode_status: EncodeStatus,
    encode_error: Option<String>,
    can_retry: bool,
    phase: String,
    requested_view: UiView,
    view_seq: u64,
    state_seq: u64,
    /// View the frontend last reported showing (user navigation).
    current_view: UiView,
    /// Whether the webview exists or is queued to be created.
    /// Set synchronously by show/destroy so controller decisions
    /// (e.g. quit when the frame closes) never depend on whether
    /// the queued main-thread operation has run yet.
    window_open: bool,
    frames_done: u64,
    frames_total: u64,
    settings: SettingsInfo,
    recovery: Vec<RecoveryInfo>,
    /// Last hotkey registration problem (conflict etc.), if any.
    /// Recording continues without that hotkey; also emitted as a
    /// `session-error` event and logged.
    hotkey_error: Option<String>,
    /// Most recent user-visible errors, oldest first, capped.
    /// Surfaced only via the user-initiated Copy diagnostics.
    recent_errors: Vec<String>,
    /// Capture backend of the most recent take (diagnostics).
    backend_name: String,
    /// Border-removal outcome of the most recent take.
    border_status: String,
    /// Capture source summary of the most recent take.
    source_summary: String,
    elapsed_ms: u64,
    region_width: u32,
    region_height: u32,
    /// Toolbar capture mode / delayed start (diagnostics only;
    /// not part of the frontend state payload).
    capture_mode: String,
    delay_secs: u32,
    /// Mirrored from the controller (see `toolbar_available`)
    /// so `get_ui_state` answers correctly even between
    /// controller commands.
    toolbar_available: bool,
    /// Pending / settled make-smaller copy, outside the
    /// webview (see `SmallerCopyInfo`).
    smaller_copy: Option<SmallerCopyInfo>,
    /// Monotonic dispatch counter for `SmallerCopyInfo::seq`;
    /// kept apart from the copy itself so clearing an outcome
    /// never reuses a sequence a webview already applied.
    smaller_copy_seq: u64,
    /// Unsaved hotkey draft reported by the webview (see
    /// `SettingsDraftInfo`).
    settings_draft: Option<SettingsDraftInfo>,
}

impl Snapshot {
    fn new(settings: &Settings) -> Self {
        Self {
            result: None,
            encoding: false,
            encode_status: EncodeStatus::Idle,
            encode_error: None,
            can_retry: false,
            phase: "idle".to_string(),
            requested_view: UiView::Settings,
            view_seq: 0,
            state_seq: 0,
            current_view: UiView::Settings,
            window_open: false,
            frames_done: 0,
            frames_total: 0,
            settings: SettingsInfo::from(settings),
            recovery: Vec::new(),
            hotkey_error: None,
            recent_errors: Vec::new(),
            backend_name: "not started yet".to_string(),
            border_status: "not requested yet".to_string(),
            source_summary: "unknown".to_string(),
            elapsed_ms: 0,
            region_width: 0,
            region_height: 0,
            capture_mode: capture_mode_name(CaptureMode::Region).to_string(),
            delay_secs: 0,
            toolbar_available: false,
            smaller_copy: None,
            smaller_copy_seq: 0,
            settings_draft: None,
        }
    }
}

struct Shared {
    snapshot: Arc<Mutex<Snapshot>>,
    cmd_tx: Sender<ControllerCmd>,
    /// Set when the app is really quitting; `ExitRequested` is
    /// prevented otherwise (no-window idle is the normal state).
    quitting: Arc<AtomicBool>,
    /// Cancel flag of the in-flight encode, if any.
    cancel_encode: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl Shared {
    fn send(&self, cmd: ControllerCmd) {
        if self.cmd_tx.send(cmd).is_err() {
            eprintln!("croploop: controller thread is gone; command dropped");
        }
    }
    fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().expect("snapshot lock").clone()
    }
}

// ---------------------------------------------------------------------------
// Controller commands / events
// ---------------------------------------------------------------------------

enum EncodeOutcome {
    Finished(ResultInfo),
    Cancelled,
    Failed(String),
}

enum ControllerCmd {
    Frame(FrameEvent),
    FrameReady {
        handle: FrameHandle,
        hwnd: isize,
        toolbar_hwnd: isize,
        overlay_hwnd: isize,
        region: Region,
    },
    FrameFailed(String),
    FrameClosed,
    Session(SessionEvent),
    TogglePause,
    HotkeyStop,
    HotkeyStatus {
        errors: Vec<String>,
    },
    EncodeDone {
        session: Option<Box<RecordSession<Backend>>>,
        outcome: EncodeOutcome,
    },
    RecordAgain,
    CloseResult,
    DeleteTake(Sender<Result<(), String>>),
    SaveSettings(SettingsPatch, Sender<Result<(), String>>),
    ReexportSmaller(MakeSmallerMode),
    RetryEncode,
    RecoverTake(PathBuf, Sender<Result<(), String>>),
    DiscardRecovery(PathBuf),
    MarkOnboardingSeen(Sender<Result<(), String>>),
    SetOnboardingSeen(bool, Sender<Result<(), String>>),
    OpenSettings,
    /// Window X: controller decides destroy vs keep-for-encoding
    /// vs quit.
    CloseMainWindow,
    /// Welcome "Get started": back to the frame, or to settings
    /// when there is no frame (never quit from a welcome button).
    DismissWelcome,
    /// Control-bar transport (record/pause/resume/stop/cancel).
    Transport(TransportAction),
    /// Control-bar resolution preset; ack reports whether the
    /// frame could be asked (the applied size returns via
    /// `RegionChanged`, after work-area clamping).
    SetRegionSize {
        width: u32,
        height: u32,
        ack: Sender<Result<(), String>>,
    },
    /// A controller-initiated toast strip reached its expiry;
    /// carries the toast generation so a newer toast (which
    /// restarted the frame's timer) is never expired early.
    ToastExpired(u64),
}

/// Control-bar transport actions; the frame toolbar and hotkeys
/// reach the same controller methods by their own routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportAction {
    Record,
    Pause,
    Resume,
    Stop,
    Cancel,
}

/// Plausible region sizes for the preset dropdown: at least the
/// frame minimum, at most a very large monitor. The frame clamps
/// to its work area on top of this.
fn validate_region_size(width: u32, height: u32) -> Result<(), String> {
    if (160..=7680).contains(&width) && (90..=4320).contains(&height) {
        Ok(())
    } else {
        Err(format!("unsupported region size {width}×{height}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Recording,
    Paused,
    Encoding,
    Result,
}

/// Toolbar state matching the controller phase, used to answer
/// non-optimistic intents (Stop, encoding Cancel) and to correct
/// optimistic ones the app rejected. Recording/paused must be
/// preserved (resize lock, pause/stop controls) whenever the
/// frame is re-shown, e.g. when the webview is closed mid-take;
/// encoding keeps its progress morph; result/idle show the idle
/// toolbar behind any expanded result panel.
fn toolbar_state_for_phase(phase: Phase) -> ToolbarState {
    match phase {
        Phase::Recording => ToolbarState::Recording,
        Phase::Paused => ToolbarState::Paused,
        Phase::Encoding => ToolbarState::Encoding,
        Phase::Idle | Phase::Result => ToolbarState::Idle,
    }
}

/// Toolbar state to push on a show-only path (the webview closed;
/// just re-show the frame), or `None` to leave the frame's state
/// untouched. A delayed-start countdown lives only in the frame
/// while the controller is still Idle/Result, so pushing Idle
/// there would clear the countdown and kill its timer — closing
/// the gear panel mid-countdown must not cancel the recording
/// that is about to start. Recording/paused/encoding still push
/// their morph, so closing the webview mid-take keeps the
/// pause/stop/progress controls (and the resize lock).
fn show_only_toolbar_state(phase: Phase) -> Option<ToolbarState> {
    match phase {
        Phase::Recording | Phase::Paused | Phase::Encoding => Some(toolbar_state_for_phase(phase)),
        Phase::Idle | Phase::Result => None,
    }
}

/// How long a preset resize may stay unconfirmed
/// before it is treated as lost. The frame normally answers with
/// `RegionChanged` within a message-loop turn; the timeout only
/// covers a request the frame dropped (e.g. resize became locked
/// before it was processed), so Record is never blocked forever
/// on a confirmation that will not arrive.
const PENDING_REGION_TIMEOUT: Duration = Duration::from_secs(5);

fn pending_region_expired(requested_at: Instant, now: Instant) -> bool {
    now.duration_since(requested_at) >= PENDING_REGION_TIMEOUT
}

// ---------------------------------------------------------------------------
// Window helpers. Creation/destruction is marshalled to the main
// thread; the controller only ever asks.
// ---------------------------------------------------------------------------

fn emit_to_main<T: Serialize + Clone>(app: &AppHandle, event: &str, payload: T) {
    if let Err(e) = app.emit_to("main", event, payload) {
        eprintln!("croploop: emit {event} to webview failed: {e}");
    }
}

/// Build the full UI state payload from the snapshot.
fn ui_state(snapshot: &Arc<Mutex<Snapshot>>) -> UiStateInfo {
    let mut snap = snapshot.lock().expect("snapshot lock");
    snap.state_seq += 1;
    UiStateInfo {
        version: env!("CARGO_PKG_VERSION"),
        state_seq: snap.state_seq,
        view: snap.requested_view,
        view_seq: snap.view_seq,
        phase: snap.phase.clone(),
        encode_status: snap.encode_status,
        encoding: snap.encoding,
        frames_done: snap.frames_done,
        frames_total: snap.frames_total,
        result: snap.result.clone(),
        encode_error: snap.encode_error.clone(),
        can_retry: snap.can_retry,
        settings: snap.settings.clone(),
        recovery: snap.recovery.clone(),
        hotkey_error: snap.hotkey_error.clone(),
        recent_errors: snap.recent_errors.clone(),
        elapsed_ms: snap.elapsed_ms,
        region_width: snap.region_width,
        region_height: snap.region_height,
        toolbar_available: snap.toolbar_available,
        smaller_copy: snap.smaller_copy.clone(),
        settings_draft: snap.settings_draft.clone(),
    }
}

/// Push the full UI state to the webview (if it exists). A
/// window created afterwards fetches the same state on load, so
/// a missed event never strands the UI.
fn publish_ui_state(app: &AppHandle, snapshot: &Arc<Mutex<Snapshot>>) {
    emit_to_main(app, "ui-state-changed", ui_state(snapshot));
}

/// Allow the asset protocol to serve this GIF (and its folder, for
/// re-exports that replace the file) so the frontend's
/// `convertFileSrc(gifPath)` preview works. Scope starts empty in
/// tauri.conf.json; only files we produced are granted.
fn allow_gif_asset(app: &AppHandle, gif_path: &Path) {
    let scope = app.asset_protocol_scope();
    if let Err(e) = scope.allow_file(gif_path) {
        eprintln!("croploop: asset scope allow_file failed: {e}");
    }
    if let Some(dir) = gif_path.parent() {
        if let Err(e) = scope.allow_directory(dir, false) {
            eprintln!("croploop: asset scope allow_directory failed: {e}");
        }
    }
}

/// Predicted finished-GIF size range from spool bytes, using
/// the encoder's measured per-quality ratios; the toolbar
/// labels it `~low–high`. A range, not a point: content moves
/// the spool-to-GIF ratio several-fold.
fn predicted_final_size_range(quality: Quality, spool_bytes: u64) -> (u64, u64) {
    quality.predicted_gif_bytes_range(spool_bytes)
}

/// Expanded-panel height in logical px for gear sections;
/// taller content scrolls inside. Clamped to the space on the
/// side the panel grows towards.
const PANEL_HEIGHT_LOGICAL: f64 = 540.0;
/// Result-card height: compact (beta.6). The card is preview +
/// facts + actions only — encoding progress no longer lives
/// here — so it no longer needs the gear sheet's height.
const RESULT_PANEL_HEIGHT_LOGICAL: f64 = 440.0;

fn panel_height_logical(view: UiView) -> f64 {
    match view {
        UiView::Result => RESULT_PANEL_HEIGHT_LOGICAL,
        _ => PANEL_HEIGHT_LOGICAL,
    }
}
/// Fallback panel width in logical px when there is no toolbar
/// to match (`--settings` / no frame): close to the full
/// toolbar row's natural width.
const PANEL_FALLBACK_WIDTH_LOGICAL: f64 = 720.0;
/// When a controller-initiated toast strip is treated as
/// expired for panel placement: the frame hides the strip
/// after 4 s, plus a small margin for the command/timer
/// round trip so the panel re-anchors only once the strip
/// has actually gone.
const TOAST_STRIP_EXPIRY: Duration = Duration::from_millis(4_250);

/// Where the expanded panel attaches: the toolbar main row's
/// intended top-left (physical px, as reported by frame events
/// / persisted in the shell sidecar), plus the quick settings
/// and region the toolbar layout is computed from. `state` is
/// the toolbar morph currently displayed (its width decides
/// where the frame actually clamps the row), and
/// `welcome` / `toast` are the strips currently showing above
/// the row (their height displaces the displayed row when the
/// whole toolbar window is clamped at the top edge, and the
/// panel must attach clear of them). `row` is `None` when no
/// live toolbar exists to expand from.
#[derive(Debug, Clone, Copy)]
struct PanelAnchor {
    row: Option<(i32, i32)>,
    settings: ToolbarSettings,
    region: Region,
    state: ToolbarState,
    welcome: bool,
    toast: bool,
    /// Desired panel height for the view being shown.
    height_logical: f64,
}

/// Placed expanded panel in physical px.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PanelPlacement {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    /// True when the panel sits above the toolbar window,
    /// strips included (its bottom edge is the anchored edge);
    /// false when it hangs below the row or is a centred
    /// fallback.
    grows_up: bool,
    /// True when anchored to a live toolbar (always-on-top,
    /// no taskbar entry); false for the centred fallback.
    anchored: bool,
}

/// Toolbar geometry panel placement is computed from, in
/// physical px: the panel's stable width (full idle row,
/// fitted to the work area), the toolbar width as currently
/// displayed (current morph, likewise fitted), the main row
/// height, and the welcome/toast strip height above the row
/// (0 when no strip shows).
#[derive(Debug, Clone, Copy)]
struct ToolbarGeometry {
    panel_width: i32,
    current_width: i32,
    row_height: i32,
    strip_height: i32,
}

/// Displayed toolbar window geometry for an intended row:
/// `(window_x, window_top, row_bottom)` in physical px. The
/// frame places the whole window — welcome/toast strip above
/// the row included — by clamping it into the work area at
/// the *current* morph width, so a strip showing near the top
/// edge pushes the displayed row down from its intended
/// position, and a narrower morph clamps less at the right
/// edge than the full row would. Panel placement must derive
/// its anchor from this displayed geometry, never from the
/// intended row alone. Pure, so it is unit-tested below.
fn displayed_toolbar_geometry(
    row: (i32, i32),
    geometry: ToolbarGeometry,
    work: Region,
) -> (i32, i32, i32) {
    let strip_height = geometry.strip_height.max(0);
    let window_height = strip_height + geometry.row_height.max(1);
    let (window_x, window_top) = clamp_toolbar_position(
        (row.0, row.1 - strip_height),
        (geometry.current_width.max(1), window_height),
        work,
    );
    (window_x, window_top, window_top + window_height)
}

/// Place the panel against the toolbar as displayed. The
/// panel width is stable (the full idle row width, fitted to
/// the work area) across recording/encoding morphs, but the
/// shared horizontal anchor is the displayed row's left edge,
/// clamped at the *current* morph width exactly as the frame
/// clamps it; the panel then shifts left only as far as its
/// own stable width needs to stay inside the work area.
/// Vertically the panel attaches clear of the whole toolbar
/// window: above the welcome/toast strip when growing up,
/// below the displayed row (which a strip clamped at the top
/// edge may have displaced downward) when growing down.
/// Growing upward is the default; downward only when the
/// space above cannot hold the panel and below holds more.
/// Height is the desired height clamped to the space on the
/// chosen side, so the panel never covers the toolbar window
/// or leaves the work area (a work area too small for the
/// toolbar window itself still keeps the panel inside it).
/// Pure, so the edge cases are unit-tested without a display.
fn panel_placement(
    row: (i32, i32),
    geometry: ToolbarGeometry,
    work: Region,
    desired_height: i32,
    gap: i32,
) -> PanelPlacement {
    let panel_width = geometry.panel_width.max(1);
    let (anchor_x, window_top, row_bottom) = displayed_toolbar_geometry(row, geometry, work);
    // Shared left-edge anchor, with the panel's stable width
    // clamped into the work area from that anchor.
    let x = clamp_toolbar_position((anchor_x, work.y), (panel_width, 1), work).0;
    let space_above = window_top - work.y - gap;
    let space_below = work.y + work.height as i32 - row_bottom - gap;
    // Upward is the default expansion; downward only when the
    // space above cannot hold the panel and below holds more.
    let grows_up = space_above >= desired_height || space_above >= space_below;
    let space = if grows_up { space_above } else { space_below };
    let height = desired_height.min(space).max(1);
    let y = if grows_up {
        window_top - gap - height
    } else {
        row_bottom + gap
    };
    // Keep the panel inside the work area even when neither
    // side has room (degenerate work area): overlapping the
    // toolbar is then unavoidable, leaving the screen is not.
    let y = y.clamp(work.y, (work.y + work.height as i32 - height).max(work.y));
    PanelPlacement {
        x,
        y,
        width: panel_width,
        height,
        grows_up,
        anchored: true,
    }
}

/// Centred fallback placement (`--settings` / no frame): a
/// borderless panel in the middle of the work area.
fn panel_fallback_placement(work: Region, scale: f64, height_logical: f64) -> PanelPlacement {
    let width = ((PANEL_FALLBACK_WIDTH_LOGICAL * scale).round() as i32)
        .min(work.width as i32)
        .max(1);
    let height = ((height_logical * scale).round() as i32)
        .min(work.height as i32)
        .max(1);
    PanelPlacement {
        x: work.x + (work.width as i32 - width) / 2,
        y: work.y + (work.height as i32 - height) / 2,
        width,
        height,
        grows_up: false,
        anchored: false,
    }
}

/// Resolve an anchor to a placement using the live monitors.
/// The work area is selected from the row anchor with the same
/// rule the frame uses. The panel width is the full (idle)
/// toolbar row width fitted to that work area — stable across
/// the recording/encoding morphs, so the panel never resizes
/// under the user when a take starts or an encode settles —
/// but the anchor it shares with the toolbar is derived from
/// the *current* morph width and the welcome/toast strip
/// currently showing, exactly as the frame clamps the
/// displayed toolbar window. Runs on the main thread.
fn resolve_panel_placement(app: &AppHandle, anchor: PanelAnchor) -> PanelPlacement {
    let monitors = app.available_monitors().unwrap_or_default();
    let work_of = |monitor: &tauri::Monitor| {
        let area = monitor.work_area();
        Region::new(
            area.position.x,
            area.position.y,
            area.size.width,
            area.size.height,
        )
    };
    if let Some(row) = anchor.row {
        let works: Vec<Region> = monitors.iter().map(work_of).collect();
        if let Some(work) = select_toolbar_work_area(row, &works) {
            let scale = monitors
                .iter()
                .find(|monitor| work_of(monitor) == work)
                .map(|monitor| monitor.scale_factor())
                .unwrap_or(1.0);
            let metrics = FrameMetrics::for_dpi((96.0 * scale).round().max(48.0) as u32);
            let fitted_width = |state: ToolbarState| {
                toolbar_layout_fitted(
                    state,
                    &anchor.settings,
                    anchor.region,
                    &ToolbarDisplay::default(),
                    metrics,
                    Some(work.width as i32),
                )
                .width
            };
            return panel_placement(
                row,
                ToolbarGeometry {
                    panel_width: fitted_width(ToolbarState::Idle),
                    current_width: fitted_width(anchor.state),
                    row_height: metrics.toolbar,
                    strip_height: toolbar_top_strip_height(metrics, anchor.toast, anchor.welcome),
                },
                work,
                (anchor.height_logical * scale).round() as i32,
                metrics.scaled(6.0),
            );
        }
    }
    // No live toolbar (or no monitors enumerated): centred
    // fallback on the primary monitor, or a plain default rect
    // when even that is unknown.
    if let Ok(Some(monitor)) = app.primary_monitor() {
        return panel_fallback_placement(
            work_of(&monitor),
            monitor.scale_factor(),
            anchor.height_logical,
        );
    }
    if let Some(monitor) = monitors.first() {
        return panel_fallback_placement(
            work_of(monitor),
            monitor.scale_factor(),
            anchor.height_logical,
        );
    }
    PanelPlacement {
        x: 0,
        y: 0,
        width: PANEL_FALLBACK_WIDTH_LOGICAL as i32,
        height: anchor.height_logical as i32,
        grows_up: false,
        anchored: false,
    }
}

/// Panel animation generation: every show / reposition /
/// destroy bumps it, so a stale animation step can never
/// resize a panel that has since moved or collapsed. The
/// check that matters runs inside each step's main-thread
/// closure, together with its writes (see `animate_panel`).
static PANEL_ANIMATION_GEN: AtomicU64 = AtomicU64::new(0);

/// Animate the panel from its current rect to `target` over
/// ~160 ms (ease-out), keeping the anchored edge fixed: a
/// panel growing upward keeps its bottom edge against the
/// toolbar window (strip included) while its top edge rises.
/// Must be called on the main thread (both callers are inside
/// `run_on_main_thread` closures): the start rect is read
/// there, then a timer thread queues one main-thread closure
/// per step so the controller never blocks on the animation.
///
/// Each step's generation check and its size/position writes
/// happen together inside that main-thread closure. Checking
/// on the timer thread and writing afterwards would race a
/// show/reposition/destroy queued in between: the stale step
/// could land after the newer placement and move the panel
/// back (or resize a recreated window). Inside the closure
/// the check is atomic with respect to every other queued
/// main-thread window operation — a superseding operation
/// either bumped the generation before this closure runs
/// (the step is dropped) or is queued behind it (its writes
/// land after this step's and win). The window is also
/// looked up inside the closure, never captured beforehand,
/// so a destroyed-and-recreated panel is never written
/// through a stale handle.
fn animate_panel(app: AppHandle, target: PanelPlacement, generation: u64) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let (Ok(start_pos), Ok(start_size)) = (window.outer_position(), window.inner_size()) else {
        return;
    };
    let (sx, sy) = (start_pos.x, start_pos.y);
    let (sw, sh) = (start_size.width as i32, start_size.height as i32);
    if (sx, sy, sw, sh) == (target.x, target.y, target.width, target.height) {
        return;
    }
    std::thread::Builder::new()
        .name("croploop-panel-anim".into())
        .spawn(move || {
            const STEPS: u32 = 14;
            for step in 1..=STEPS {
                // Cheap early exit only; the authoritative
                // check is inside the queued closure below.
                if PANEL_ANIMATION_GEN.load(Ordering::SeqCst) != generation {
                    return;
                }
                std::thread::sleep(Duration::from_millis(12));
                let t = step as f64 / f64::from(STEPS);
                let eased = 1.0 - (1.0 - t).powi(3);
                let lerp =
                    |from: i32, to: i32| from + ((f64::from(to - from)) * eased).round() as i32;
                let width = lerp(sw, target.width).max(1);
                let height = lerp(sh, target.height).max(1);
                // The anchored edge stays put: bottom edge when
                // growing up, top edge otherwise. X lerps to the
                // shared anchor, so the left edge stays aligned
                // with the displayed toolbar row throughout.
                // The final step (eased == 1.0) lands exactly on
                // `target`, so no separate settling write is
                // needed.
                let x = lerp(sx, target.x);
                let y = if target.grows_up {
                    target.y + target.height - height
                } else {
                    lerp(sy, target.y)
                };
                let app = app.clone();
                let queued = app.clone().run_on_main_thread(move || {
                    if PANEL_ANIMATION_GEN.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.set_size(PhysicalSize::new(width as u32, height as u32));
                        let _ = window.set_position(PhysicalPosition::new(x, y));
                    }
                });
                if queued.is_err() {
                    return;
                }
            }
        })
        .expect("spawn panel animation thread");
}

/// Show the expanded panel on `view`, creating the borderless
/// webview if needed and expanding it from the toolbar anchor.
///
/// The requested view + sequence are recorded in the snapshot
/// *before* creation is queued, so a fresh webview's initial
/// `get_ui_state` fetch already carries the right view even
/// though the `show-view` event below fires before it has
/// listeners. Creation/show/destroy are all queued on the main
/// thread in call order (never a synchronous existence check
/// followed by an async create): a destroy queued earlier runs
/// first and this creates a fresh window, instead of showing a
/// window that is about to be destroyed and queueing nothing —
/// one of the beta.1 dead-window races.
fn show_main_window(
    app: &AppHandle,
    snapshot: &Arc<Mutex<Snapshot>>,
    view: UiView,
    anchor: PanelAnchor,
) {
    {
        let mut snap = snapshot.lock().expect("snapshot lock");
        snap.requested_view = view;
        snap.view_seq += 1;
        snap.window_open = true;
    }
    publish_ui_state(app, snapshot);
    let generation = PANEL_ANIMATION_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        let placement = resolve_panel_placement(&app, anchor);
        if let Some(window) = app.get_webview_window("main") {
            exclude_main_from_capture(&window);
            let _ = window.set_always_on_top(placement.anchored);
            let _ = window.set_skip_taskbar(placement.anchored);
            let _ = window.show();
            let _ = window.set_focus();
            animate_panel(app.clone(), placement, generation);
            return;
        }
        // Borderless, non-resizable, no taskbar entry while
        // anchored: the panel reads as the toolbar expanded,
        // not as a separate window. Created hidden at a
        // collapsed height against the anchored edge, then
        // shown and animated open.
        let collapsed_height = 48.min(placement.height);
        let collapsed_y = if placement.grows_up {
            placement.y + placement.height - collapsed_height
        } else {
            placement.y
        };
        match WebviewWindowBuilder::new(&app, "main", WebviewUrl::App("index.html".into()))
            .title("CropLoop")
            .decorations(false)
            .resizable(false)
            .always_on_top(placement.anchored)
            .skip_taskbar(placement.anchored)
            .shadow(true)
            .visible(false)
            .build()
        {
            Ok(window) => {
                exclude_main_from_capture(&window);
                let _ = window.set_size(PhysicalSize::new(
                    placement.width as u32,
                    collapsed_height as u32,
                ));
                let _ = window.set_position(PhysicalPosition::new(placement.x, collapsed_y));
                let _ = window.show();
                let _ = window.set_focus();
                animate_panel(app.clone(), placement, generation);
            }
            Err(e) => eprintln!("croploop: creating panel failed: {e}"),
        }
    });
}

/// Re-anchor an open panel after the toolbar moved (drag end):
/// snap to the new placement without touching the view, so
/// local navigation (help/diagnostics/…) is never overridden.
/// No-op when the panel is collapsed; queued on the main
/// thread in controller order like show/destroy, and the
/// existence check inside the closure means a destroy queued
/// earlier still wins.
fn reposition_main_window(app: &AppHandle, anchor: PanelAnchor) {
    PANEL_ANIMATION_GEN.fetch_add(1, Ordering::SeqCst);
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        if let Some(window) = app.get_webview_window("main") {
            let placement = resolve_panel_placement(&app, anchor);
            let _ = window.set_always_on_top(placement.anchored);
            let _ = window.set_skip_taskbar(placement.anchored);
            let _ = window.set_size(PhysicalSize::new(
                placement.width as u32,
                placement.height as u32,
            ));
            let _ = window.set_position(PhysicalPosition::new(placement.x, placement.y));
        }
    });
}

/// Keep CropLoop's own panel out of the capture, like the frame:
/// a panel overlapping the region must not appear in the GIF.
/// Idempotent; failure only logs.
fn exclude_main_from_capture(window: &tauri::WebviewWindow) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            // SAFETY: hwnd belongs to this live window.
            if let Err(e) = unsafe { croploop_capture::exclude_window_from_capture(hwnd.0) } {
                eprintln!("croploop: excluding panel from capture failed: {e}");
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Destroy the panel webview (never hide it: a hidden webview
/// would keep its RAM in the idle budget). Queued on the main
/// thread like creation, preserving operation order.
fn destroy_main_window(app: &AppHandle, snapshot: &Arc<Mutex<Snapshot>>) {
    snapshot.lock().expect("snapshot lock").window_open = false;
    PANEL_ANIMATION_GEN.fetch_add(1, Ordering::SeqCst);
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        if let Some(window) = app.get_webview_window("main") {
            if let Err(e) = window.destroy() {
                eprintln!("croploop: destroying panel failed: {e}");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Frame thread
// ---------------------------------------------------------------------------

/// Spawn the native frame on its own thread, seeded from the
/// persisted settings + shell state (region restored or
/// drag-select, toolbar position, quick settings, welcome
/// prompt). The callback forwards intents to the controller; the
/// handle + raw HWNDs are sent back first so the controller can
/// drive the shell and exclude all three windows from capture.
fn spawn_frame_thread(tx: Sender<ControllerCmd>, config: FrameConfig) {
    std::thread::Builder::new()
        .name("croploop-frame".into())
        .spawn(move || {
            use croploop_frame::FrameWindow;
            let intent_tx = tx.clone();
            let mut frame = match FrameWindow::new(
                config,
                Box::new(move |event| {
                    let _ = intent_tx.send(ControllerCmd::Frame(event));
                }),
            ) {
                Ok(frame) => frame,
                Err(e) => {
                    let _ = tx.send(ControllerCmd::FrameFailed(e.to_string()));
                    return;
                }
            };
            let _ = tx.send(ControllerCmd::FrameReady {
                handle: frame.handle(),
                hwnd: frame.raw_handle(),
                toolbar_hwnd: frame.toolbar_raw_handle(),
                overlay_hwnd: frame.overlay_raw_handle(),
                region: frame.region(),
            });
            frame.show();
            frame.run_message_loop();
            let _ = tx.send(ControllerCmd::FrameClosed);
        })
        .expect("spawn frame thread");
}

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

struct Controller {
    app: AppHandle,
    rx: Receiver<ControllerCmd>,
    tx: Sender<ControllerCmd>,
    snapshot: Arc<Mutex<Snapshot>>,
    quitting: Arc<AtomicBool>,
    cancel_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    settings: Settings,
    session: Option<RecordSession<Backend>>,
    phase: Phase,
    encoding: bool,
    frame: Option<FrameHandle>,
    frame_hwnd: isize,
    toolbar_hwnd: isize,
    overlay_hwnd: isize,
    /// Toolbar Close / Esc-at-startup received: the shell windows
    /// are being destroyed, so dialogues must not be owned by
    /// them and setters are no-ops. Cleared when a frame is ready.
    frame_closing: bool,
    /// Persisted shell state (sidecar) and its write throttle:
    /// region changes stream in during a drag, so writes are
    /// coalesced and flushed on the next settled intent.
    shell: ShellState,
    shell_dirty: bool,
    last_shell_write: Instant,
    /// A region the frame has actually confirmed (restored,
    /// drag-selected, preset-applied). Record rejects until this
    /// is set, so the seed region behind the startup drag-select
    /// can never be captured unselected.
    region_confirmed: bool,
    /// Welcome prompt dismissed this session (without
    /// don't-show-again): do not reshow it on a frame respawn.
    welcome_dismissed: bool,
    /// Best-known welcome strip visibility on the live frame,
    /// for panel placement (the strip displaces the displayed
    /// toolbar row near the top edge). Updated wherever this
    /// controller shows/hides the strip or the frame reports
    /// its dismissal; seeded from the frame config at spawn.
    welcome_visible: bool,
    /// Best-known toast strip visibility, likewise. Only
    /// controller-initiated toasts are tracked (with their
    /// expiry, via `toast_generation`); a toast the frame
    /// raises on its own is not reported back, so placement
    /// can only account for it once a tracked strip change
    /// next re-anchors the panel.
    toast_visible: bool,
    toast_generation: u64,
    /// Recovery offers existed at startup: announce them by
    /// toolbar toast once the frame is ready (no startup window).
    recovery_pending_toast: bool,
    frame_alive: bool,
    frame_alive_flag: Arc<AtomicBool>,
    /// Whether this process should have a native frame at all
    /// (Windows, not `--settings`).
    want_frame: bool,
    hotkeys: Option<win::HotkeyControl>,
    /// Click-highlight button polling (Windows; a no-op poller
    /// elsewhere). Polled in the controller loop while recording
    /// and re-seeded at record start/resume so the Record/Resume
    /// click itself never becomes a highlight.
    click_poller: croploop_capture::ClickPoller,
    /// Frame was closed while a take/result existed: quit once the
    /// webview is closed instead of lingering invisibly.
    quit_after_result_close: bool,
    /// Spool of the most recent take, for retry/re-export when the
    /// session object is gone (e.g. recovered take).
    last_spool: Option<PathBuf>,
    last_result: Option<ResultInfo>,
    spool_dir: PathBuf,
    pending_pump_error: Option<String>,
    /// Last frame-confirmed region; webview Record starts on
    /// it, exactly as the toolbar Record would.
    /// Only frame-confirmed regions land here (and in the
    /// snapshot): a requested preset size is never stored here
    /// before the frame applies and clamps it.
    last_region: Option<Region>,
    /// Preset size asked of the frame but not yet confirmed by
    /// its `RegionChanged`, with when it was asked. Record is
    /// rejected while this is set (and unexpired) so a take can
    /// never start on requested-but-unapplied dimensions, which
    /// may exceed the capture source. Cleared on `RegionChanged`,
    /// frame close/failure, and a fresh frame's initial region.
    pending_region_size: Option<((u32, u32), Instant)>,
    /// Throttles elapsed-clock snapshot publishes while recording.
    last_elapsed_publish: Instant,
    /// Throttles elapsed/size pushes to the toolbar (~1/s).
    last_toolbar_push: Instant,
}

impl Controller {
    /// Whether a live toolbar can carry encoding progress +
    /// Cancel right now.
    fn toolbar_available(&self) -> bool {
        toolbar_available(self.frame_alive, self.frame_closing)
    }

    /// Mirror toolbar availability into the snapshot, so a
    /// panel created before the next `sync_snapshot` (encode
    /// starting as the frame closes, say) still renders the
    /// right progress surface from its first fetch.
    fn note_toolbar_availability(&self) {
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .toolbar_available = self.toolbar_available();
    }

    /// Record a dispatched make-smaller copy outside the
    /// webview, replacing any earlier outcome: the panel is
    /// normally destroyed for the encode, so this pending
    /// record (and the outcome `on_encode_done` settles it
    /// into) is what the recreated result card restores.
    fn note_smaller_copy_pending(&self, mode: MakeSmallerMode, baseline: &ResultInfo) {
        let mut snap = self.snapshot.lock().expect("snapshot lock");
        snap.smaller_copy_seq += 1;
        let seq = snap.smaller_copy_seq;
        snap.smaller_copy = Some(SmallerCopyInfo {
            seq,
            mode: SmallerModeInfo::from(mode),
            status: SmallerCopyStatus::Pending,
            baseline: SmallerCopyBaseline::from(baseline),
        });
    }

    /// Forget any pending / settled smaller copy: its take is
    /// being superseded or discarded, so its outcome must not
    /// greet the next one.
    fn clear_smaller_copy(&self) {
        self.snapshot.lock().expect("snapshot lock").smaller_copy = None;
    }

    /// Expand the panel on `view` (creating the webview if
    /// needed), anchored to the live toolbar row when there is
    /// one. The row position is the last frame-reported /
    /// persisted one; with no live frame the panel falls back
    /// to a centred borderless sheet.
    fn show_view(&self, view: UiView) {
        let mut anchor = self.panel_anchor();
        anchor.height_logical = panel_height_logical(view);
        show_main_window(&self.app, &self.snapshot, view, anchor);
    }

    fn panel_anchor(&self) -> PanelAnchor {
        PanelAnchor {
            row: if self.frame_alive && !self.frame_closing {
                self.shell.toolbar_position
            } else {
                None
            },
            settings: toolbar_settings(&self.settings, &self.shell),
            region: self
                .last_region
                .or(self.shell.region)
                .unwrap_or_else(|| Region::new(200, 200, 800, 450)),
            // Current morph width for the shared anchor; the
            // panel width itself stays the stable idle width.
            // A delayed-start countdown is frame-local (phase
            // still Idle/Result here) and offers no gear
            // control, so a panel forced open mid-countdown
            // anchors at the idle width instead.
            state: toolbar_state_for_phase(self.phase),
            welcome: self.welcome_visible,
            toast: self.toast_visible,
            height_logical: panel_height_logical(
                self.snapshot.lock().expect("snapshot lock").requested_view,
            ),
        }
    }

    /// Re-anchor an open panel after the toolbar geometry it
    /// attaches to changed (strip appeared/expired, toolbar
    /// dragged). No-op when the panel is collapsed.
    fn reposition_panel_if_open(&self) {
        if self.snapshot.lock().expect("snapshot lock").window_open {
            reposition_main_window(&self.app, self.panel_anchor());
        }
    }

    /// Record a welcome-strip visibility change on the live
    /// frame and move an open panel clear of (or back against)
    /// the toolbar window it displaces.
    fn note_welcome_strip(&mut self, visible: bool) {
        if self.welcome_visible != visible {
            self.welcome_visible = visible;
            self.reposition_panel_if_open();
        }
    }

    /// Forget both strips (frame closed/failed/respawning):
    /// the next anchor must not offset for a strip that no
    /// longer exists, and a pending toast-expiry timer must
    /// not fire against a later toast.
    fn clear_strips(&mut self) {
        self.welcome_visible = false;
        self.toast_visible = false;
        self.toast_generation += 1;
    }

    /// Mirror controller-owned state into the snapshot and push
    /// the full UI state to the window. Called after every
    /// command so the frontend never renders from stale or
    /// partially-updated state.
    fn sync_snapshot(&mut self) {
        // Live elapsed while a take is running; frozen elsewhere
        // (begin_encode / encode-finished set the final value).
        if matches!(self.phase, Phase::Recording | Phase::Paused) {
            if let Some(session) = &self.session {
                self.snapshot.lock().expect("snapshot lock").elapsed_ms =
                    session.elapsed().as_millis() as u64;
            }
        }
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.phase = match self.phase {
                Phase::Idle => "idle",
                Phase::Recording => "recording",
                Phase::Paused => "paused",
                Phase::Encoding => "encoding",
                Phase::Result => "result",
            }
            .to_string();
            snap.encoding = self.encoding;
            snap.toolbar_available = self.toolbar_available();
            snap.can_retry = derive_can_retry(
                snap.encode_status,
                self.last_spool.as_ref().is_some_and(|p| p.exists()),
                self.last_result.is_some(),
            );
        }
        publish_ui_state(&self.app, &self.snapshot);
    }

    fn set_encode_status(&mut self, status: EncodeStatus, error: Option<String>) {
        let mut snap = self.snapshot.lock().expect("snapshot lock");
        snap.encode_status = status;
        snap.encode_error = error;
    }

    /// Surface an error to the user (toast above the toolbar,
    /// plus the webview if open), log it, and remember it for
    /// Copy diagnostics. Consecutive duplicates are stored once
    /// so a repeating pump error cannot flood the list.
    fn report_error(&mut self, message: &str) {
        eprintln!("croploop: {message}");
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            if snap.recent_errors.last().map(String::as_str) != Some(message) {
                snap.recent_errors.push(message.to_string());
                let excess = snap.recent_errors.len().saturating_sub(10);
                if excess > 0 {
                    snap.recent_errors.drain(..excess);
                }
            }
        }
        self.toast(message);
        emit_to_main(&self.app, "session-error", message.to_string());
        publish_ui_state(&self.app, &self.snapshot);
    }

    /// Push elapsed seconds + predicted-final size estimate to
    /// the toolbar/rectangle, about once a second while
    /// recording (and once on pause, frozen). The raw spool
    /// overstates the finished GIF by roughly half, so the
    /// toolbar shows the prediction (labelled `~` there), not
    /// the spool bytes.
    fn push_toolbar_clock(&mut self) {
        self.last_toolbar_push = Instant::now();
        let Some(frame) = &self.frame else { return };
        let elapsed_secs = self
            .session
            .as_ref()
            .map(|session| session.elapsed().as_secs())
            .unwrap_or(0);
        frame.set_elapsed(elapsed_secs);
        let estimate = self
            .session
            .as_ref()
            .and_then(|session| session.spool_path().map(Path::to_path_buf))
            .or_else(|| self.last_spool.clone())
            .and_then(|spool| std::fs::metadata(spool).ok())
            .map(|metadata| predicted_final_size_range(self.settings.quality, metadata.len()));
        frame.set_size_estimate(estimate);
    }

    fn run(mut self) {
        // Recovery scan before anything can record over the spool
        // dir: leftover spools are offered, never silently deleted.
        let offers = scan_recovery(&self.spool_dir);
        if !offers.is_empty() {
            eprintln!(
                "croploop: {} recoverable spool(s) in {}",
                offers.len(),
                self.spool_dir.display()
            );
            for offer in &offers {
                eprintln!(
                    "croploop:   {} ({}x{}, {} frames{})",
                    offer.spool_path.display(),
                    offer.width,
                    offer.height,
                    offer.frames,
                    if offer.truncated { ", truncated" } else { "" }
                );
            }
        }
        self.snapshot.lock().expect("snapshot lock").recovery =
            offers.iter().map(RecoveryInfo::from).collect();
        self.recovery_pending_toast = !offers.is_empty();
        self.note_shell_in_snapshot();
        // Startup goes straight to the rectangle + toolbar: no
        // webview at all in the normal path (welcome is the
        // toolbar prompt, recovery waits in the gear panel and
        // is announced by toast). Only --settings / no-frame
        // opens the gear panel.
        if let Some(view) = startup_view(self.want_frame) {
            self.show_view(view);
        }

        if self.want_frame {
            let config = self.frame_config();
            self.clear_strips();
            self.welcome_visible = config.show_welcome;
            spawn_frame_thread(self.tx.clone(), config);
        }

        loop {
            let recording = matches!(self.phase, Phase::Recording | Phase::Paused);
            // A dirty shell sidecar (region drag in progress)
            // also wakes the loop so the coalesced write flushes
            // even when no further intent arrives.
            let cmd = if recording || self.shell_dirty {
                let timeout = if recording { 16 } else { 250 };
                match self.rx.recv_timeout(Duration::from_millis(timeout)) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match self.rx.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => break,
                }
            };
            if let Some(cmd) = cmd {
                if !self.handle(cmd) {
                    break; // quitting
                }
                self.sync_snapshot();
            }
            if let Some(message) = self.pending_pump_error.take() {
                self.report_error(&message);
            }
            if matches!(self.phase, Phase::Recording | Phase::Paused) {
                if let Some(session) = &mut self.session {
                    if let Err(e) = session.pump(Duration::from_millis(16)) {
                        // Source-lost/cap/safety are finalized inside
                        // the session and arrive as events; anything
                        // surfacing here is reported (deduplicated in
                        // diagnostics), recording state is re-read
                        // from the session below.
                        let message = format!("recording error ({}): {e}", e.code());
                        // Deferred: session is borrowed here.
                        self.pending_pump_error = Some(message);
                        if session.state() == SessionState::Idle {
                            self.phase = Phase::Idle;
                            self.stop_hotkeys();
                            self.frame_set_toolbar_state(ToolbarState::Idle);
                        }
                    }
                }
            }
            if let Some(message) = self.pending_pump_error.take() {
                self.report_error(&message);
            }
            // Click highlights: poll the mouse buttons once per
            // loop (~16-32 ms while recording) and feed fresh
            // presses to the session in region-relative
            // coordinates. Only while actually recording — clicks
            // during pause are not part of the take — and only
            // when the take started with highlights on (the
            // session config is frozen for the take). The session
            // timestamps and bounds-checks the point.
            if self.phase == Phase::Recording
                && self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.config().click_highlights)
            {
                if let Some((screen_x, screen_y)) = self.click_poller.poll() {
                    if let (Some(region), Some(session)) = (self.last_region, &mut self.session) {
                        session.note_click(screen_x - region.x, screen_y - region.y);
                    }
                }
            }
            // Toolbar/rectangle clock + size estimate: ~1/s
            // while recording. Paused is excluded: the clock is
            // frozen then and the pause transition pushed it.
            if self.phase == Phase::Recording
                && self.last_toolbar_push.elapsed() >= Duration::from_secs(1)
            {
                self.push_toolbar_clock();
            }
            // Webview clock: republish ~4×/s while recording
            // (only when the window exists — no webview, no cost).
            if self.phase == Phase::Recording
                && self.last_elapsed_publish.elapsed() >= Duration::from_millis(250)
                && self.snapshot.lock().expect("snapshot lock").window_open
            {
                self.last_elapsed_publish = Instant::now();
                self.sync_snapshot();
            }
            // Flush a coalesced shell-sidecar write (region drag).
            if self.shell_dirty && self.last_shell_write.elapsed() >= Duration::from_millis(500) {
                self.persist_shell();
            }
        }
    }

    /// Returns false when the controller should exit (app quitting).
    fn handle(&mut self, cmd: ControllerCmd) -> bool {
        match cmd {
            ControllerCmd::Frame(event) => return self.on_frame_event(event),
            ControllerCmd::FrameReady {
                handle,
                hwnd,
                toolbar_hwnd,
                overlay_hwnd,
                region,
            } => {
                self.frame = Some(handle);
                self.frame_hwnd = hwnd;
                self.toolbar_hwnd = toolbar_hwnd;
                self.overlay_hwnd = overlay_hwnd;
                self.frame_alive = true;
                self.frame_closing = false;
                self.frame_alive_flag.store(true, Ordering::SeqCst);
                // Any preset asked of a previous frame is moot.
                // The seeded region is only confirmed when it was
                // restored; behind the startup drag-select it is
                // a placeholder Record must not capture.
                self.pending_region_size = None;
                self.region_confirmed = self.shell.region.is_some();
                self.note_region(region);
                if self.region_confirmed {
                    // Persist the region as clamped to its
                    // monitor by the frame, not the stale seed.
                    self.shell.region = Some(region);
                    self.persist_shell();
                }
                if self.recovery_pending_toast {
                    self.recovery_pending_toast = false;
                    self.toast("An unfinished recording was kept — open Settings to recover it");
                }
            }
            ControllerCmd::FrameFailed(message) => {
                eprintln!("croploop: native frame unavailable ({message}); opening settings");
                self.pending_region_size = None;
                self.clear_strips();
                self.frame_alive = false;
                self.frame_closing = false;
                self.frame_alive_flag.store(false, Ordering::SeqCst);
                self.show_view(if self.settings.onboarding_seen {
                    UiView::Settings
                } else {
                    UiView::Welcome
                });
            }
            ControllerCmd::FrameClosed => {
                // No frame will confirm a pending preset now;
                // `last_region` is retained for display only and
                // Record rejects until a frame is live again.
                self.pending_region_size = None;
                self.clear_strips();
                self.frame_alive = false;
                self.frame_alive_flag.store(false, Ordering::SeqCst);
            }
            ControllerCmd::Session(event) => self.on_session_event(event),
            ControllerCmd::TogglePause => match self.phase {
                Phase::Recording => self.pause(),
                Phase::Paused => self.resume(),
                _ => {}
            },
            ControllerCmd::HotkeyStop => {
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    // begin_encode answers the toolbar with the
                    // Encoding morph, as for toolbar Stop.
                    self.begin_encode();
                    if matches!(self.phase, Phase::Recording | Phase::Paused) {
                        self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                    }
                }
            }
            ControllerCmd::HotkeyStatus { errors } => {
                if errors.is_empty() {
                    self.snapshot.lock().expect("snapshot lock").hotkey_error = None;
                } else {
                    // Conflict (another app owns the combo) or an
                    // unparsable setting: recording continues, the
                    // frame toolbar still works.
                    self.snapshot.lock().expect("snapshot lock").hotkey_error =
                        Some(errors.join("; "));
                    for error in &errors {
                        self.report_error(error);
                    }
                }
            }
            ControllerCmd::EncodeDone { session, outcome } => self.on_encode_done(session, outcome),
            ControllerCmd::RecordAgain => self.record_again(),
            ControllerCmd::CloseResult => return self.close_result(),
            ControllerCmd::DeleteTake(ack) => {
                let _ = ack.send(self.delete_take());
            }
            ControllerCmd::SaveSettings(patch, ack) => {
                // Field-scoped patch, merged into the current
                // settings here in the controller: a gear-sheet
                // save can never revert a toolbar choice made
                // after the sheet's snapshot was taken.
                let outcome = self.save_settings_patch(patch);
                if outcome.is_ok() {
                    // Keep the toolbar display in step with the
                    // persisted quick settings.
                    self.sync_toolbar_settings();
                }
                let _ = ack.send(outcome);
            }
            ControllerCmd::ReexportSmaller(mode) => self.reexport_smaller(mode),
            ControllerCmd::RetryEncode => self.retry_encode(),
            ControllerCmd::RecoverTake(path, ack) => {
                let _ = ack.send(self.recover_take(path));
            }
            ControllerCmd::DiscardRecovery(path) => self.discard_recovery(&path),
            ControllerCmd::MarkOnboardingSeen(ack) => {
                let outcome = self.set_onboarding_seen(true);
                if outcome.is_ok() {
                    self.welcome_dismissed = true;
                    if self.frame_alive && !self.frame_closing {
                        if let Some(frame) = &self.frame {
                            frame.set_welcome_prompt(false);
                        }
                        self.note_welcome_strip(false);
                    }
                }
                let _ = ack.send(outcome);
            }
            ControllerCmd::SetOnboardingSeen(seen, ack) => {
                let outcome = self.set_onboarding_seen(seen);
                if outcome.is_ok() {
                    // Gear-sheet welcome toggle takes effect on
                    // the toolbar prompt immediately when idle;
                    // mid-take it applies from the next launch /
                    // frame respawn instead of covering transport.
                    self.welcome_dismissed = seen;
                    if matches!(self.phase, Phase::Idle | Phase::Result)
                        && self.frame_alive
                        && !self.frame_closing
                    {
                        if let Some(frame) = &self.frame {
                            frame.set_welcome_prompt(!seen);
                        }
                        self.note_welcome_strip(!seen);
                    }
                }
                let _ = ack.send(outcome);
            }
            ControllerCmd::OpenSettings => self.show_view(UiView::Settings),
            ControllerCmd::CloseMainWindow => return self.close_main_window(),
            ControllerCmd::Transport(action) => self.on_transport(action),
            ControllerCmd::SetRegionSize { width, height, ack } => {
                let _ = ack.send(self.set_region_size(width, height));
            }
            ControllerCmd::ToastExpired(generation) => {
                if generation == self.toast_generation && self.toast_visible {
                    self.toast_visible = false;
                    self.reposition_panel_if_open();
                }
            }
            ControllerCmd::DismissWelcome => {
                if !self
                    .snapshot
                    .lock()
                    .expect("snapshot lock")
                    .recovery
                    .is_empty()
                {
                    // A leftover take was waiting behind the welcome.
                    self.show_view(UiView::Recovery);
                } else if self.frame_alive {
                    destroy_main_window(&self.app, &self.snapshot);
                    // Recording may have started from the frame
                    // while the welcome was open; keep its state.
                    self.frame_show_current();
                } else {
                    self.show_view(UiView::Settings);
                }
            }
        }
        true
    }

    /// Remember a frame-confirmed region (webview Record target
    /// and preset size). Only size reaches the snapshot:
    /// position changes while dragging must not spam the webview.
    fn note_region(&mut self, region: Region) {
        self.last_region = Some(region);
        let mut snap = self.snapshot.lock().expect("snapshot lock");
        snap.region_width = region.width;
        snap.region_height = region.height;
    }

    fn on_transport(&mut self, action: TransportAction) {
        match action {
            TransportAction::Record => {
                if self.want_frame
                    && !self.frame_alive
                    && !self.encoding
                    && !matches!(self.phase, Phase::Recording | Phase::Paused)
                {
                    // The frame was closed (e.g. mid-take) but its
                    // last region is retained: never start capture
                    // on it with no visible frame to pause/stop.
                    // Record again reopens the frame explicitly.
                    self.report_error(
                        "the frame is closed — use Record again to reopen it before recording",
                    );
                    self.show_view(UiView::Result);
                } else {
                    match self.last_region {
                        Some(region) => self.start_recording(region),
                        None => {
                            self.report_error(
                                "no frame yet — position the frame, then press Record",
                            );
                            self.show_view(UiView::Result);
                        }
                    }
                }
            }
            TransportAction::Pause => self.pause(),
            TransportAction::Resume => self.resume(),
            TransportAction::Stop => {
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                    if matches!(self.phase, Phase::Recording | Phase::Paused) {
                        self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                    }
                }
            }
            // Webview Cancel mirrors the toolbar Cancel by phase
            // (encoding cancel keeps the spool for Retry).
            TransportAction::Cancel => {
                self.on_cancel_intent(toolbar_state_for_phase(self.phase).into())
            }
        }
    }

    fn set_region_size(&mut self, width: u32, height: u32) -> Result<(), String> {
        validate_region_size(width, height)?;
        if matches!(self.phase, Phase::Recording | Phase::Paused) || self.encoding {
            return Err("region size is locked while recording".into());
        }
        match (&self.frame, self.frame_alive && !self.frame_closing) {
            (Some(frame), true) => {
                frame.set_region_size(width, height);
                // Requested size stays pending, separate from the
                // confirmed `last_region`/snapshot size, until the
                // frame's RegionChanged reports the clamped size
                // actually applied. Record rejects meanwhile (see
                // start_recording), so unconfirmed dimensions that
                // may exceed the source can never start a take.
                self.pending_region_size = Some(((width, height), Instant::now()));
                Ok(())
            }
            _ => Err("the frame is not running in this window".into()),
        }
    }

    /// Answer/correct the toolbar morph (Stop and encoding
    /// Cancel are not optimistic in the frame; Record/Pause/
    /// Resume are, and are corrected here on rejection).
    fn frame_set_toolbar_state(&self, state: ToolbarState) {
        if let Some(frame) = &self.frame {
            frame.set_toolbar_state(state);
        }
    }

    /// Non-modal message strip above the toolbar. No-op when
    /// there is no live frame (the webview shows the same text).
    /// Tracks the strip for panel placement: an open panel
    /// re-anchors clear of the strip when it appears and again
    /// when it expires (the frame hides it after 4 s; the
    /// expiry timer here runs slightly longer so the panel
    /// never moves back before the strip is actually gone,
    /// and a newer toast supersedes the pending expiry).
    fn toast(&mut self, message: &str) {
        if self.frame_alive && !self.frame_closing {
            if let Some(frame) = &self.frame {
                frame.show_toast(message);
                let appeared = !self.toast_visible;
                self.toast_visible = true;
                self.toast_generation += 1;
                let generation = self.toast_generation;
                let tx = self.tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("croploop-toast-expiry".into())
                    .spawn(move || {
                        std::thread::sleep(TOAST_STRIP_EXPIRY);
                        let _ = tx.send(ControllerCmd::ToastExpired(generation));
                    });
                if let Err(e) = spawned {
                    // The strip still shows; only its expiry
                    // re-anchor is lost. The next tracked strip
                    // change re-anchors the panel regardless.
                    eprintln!("croploop: toast expiry timer failed: {e}");
                }
                if appeared {
                    self.reposition_panel_if_open();
                }
            }
        }
    }

    /// Frame config seeded from persisted settings + shell
    /// state, for first spawn and respawn alike: restored region
    /// or drag-select, remembered toolbar position, quick
    /// settings, welcome prompt on first run only.
    fn frame_config(&self) -> FrameConfig {
        FrameConfig {
            region: self
                .last_region
                .or(self.shell.region)
                .unwrap_or_else(|| Region::new(200, 200, 800, 450)),
            state: FrameState::Idle,
            settings: toolbar_settings(&self.settings, &self.shell),
            restored_region: self.region_confirmed && self.shell.region.is_some(),
            show_welcome: !self.settings.onboarding_seen && !self.welcome_dismissed,
            toolbar_position: self.shell.toolbar_position,
        }
    }

    /// Persist the shell sidecar now (settled intent), clearing
    /// the dirty flag. Failures only log: the in-memory shell
    /// state still drives this session.
    fn persist_shell(&mut self) {
        self.shell_dirty = false;
        self.last_shell_write = Instant::now();
        if let Some(path) = shell_state_path() {
            if let Err(e) = self.shell.save(&path) {
                eprintln!(
                    "croploop: saving shell state to {} failed: {e}",
                    path.display()
                );
            }
        }
    }

    /// Persist a candidate shell state definitively (mode/delay
    /// quick settings): in-memory state advances only once the
    /// sidecar write has succeeded, mirroring the settings-save
    /// rule. With no config directory the choice simply does not
    /// survive a restart, as with region/position writes.
    fn persist_shell_candidate(&mut self, candidate: ShellState) -> Result<(), String> {
        if let Some(path) = shell_state_path() {
            candidate
                .save(&path)
                .map_err(|e| format!("saving shell state to {} failed: {e}", path.display()))?;
        }
        self.shell = candidate;
        self.shell_dirty = false;
        self.last_shell_write = Instant::now();
        self.note_shell_in_snapshot();
        Ok(())
    }

    fn note_shell_in_snapshot(&self) {
        let mut snap = self.snapshot.lock().expect("snapshot lock");
        snap.capture_mode = capture_mode_name(self.shell.mode).to_string();
        snap.delay_secs = self.shell.delay_secs;
    }

    /// Re-sync the toolbar quick-settings display from persisted
    /// state (after a rejected change, or a gear-sheet save).
    fn sync_toolbar_settings(&self) {
        if let Some(frame) = &self.frame {
            frame.set_toolbar_settings(toolbar_settings(&self.settings, &self.shell));
        }
    }

    /// Quick setting that lives in the session settings file
    /// (fps/quality/cursor): persist through the existing
    /// definitive save path, and revert the toolbar display to
    /// the persisted values when the save fails, so the toolbar
    /// never shows a value that was not saved.
    fn apply_toolbar_setting(&mut self, patch: impl FnOnce(&mut SettingsPatch)) {
        let mut settings_patch = SettingsPatch::default();
        patch(&mut settings_patch);
        if let Err(message) = self.save_settings_patch(settings_patch) {
            self.report_error(&format!("quick setting not saved: {message}"));
            self.sync_toolbar_settings();
        }
    }

    fn frame_show_idle(&mut self) {
        self.frame_set_toolbar_state(ToolbarState::Idle);
        if self.frame_alive && !self.frame_closing {
            if let Some(frame) = &self.frame {
                frame.set_selection_visible(true);
                frame.show();
            }
        }
    }

    /// Re-show the frame when the webview goes away, without
    /// disturbing whatever the frame is doing. Mid-take the
    /// recording/paused/encoding morph is pushed (forcing Idle
    /// would unlock resize and drop pause/stop while capture
    /// continues); when Idle/Result nothing is pushed, because a
    /// delayed-start countdown may be running in the frame and
    /// pushing Idle would clear it and kill its timer. Showing
    /// the shell alone does not reset its state.
    fn frame_show_current(&mut self) {
        if let Some(state) = show_only_toolbar_state(self.phase) {
            self.frame_set_toolbar_state(state);
        }
        if self.frame_alive && !self.frame_closing {
            if let Some(frame) = &self.frame {
                frame.show();
            }
        }
    }

    /// Show the frame, respawning its thread if it was closed
    /// (e.g. Record again after closing the frame mid-take),
    /// seeded with the retained region/settings/position.
    fn show_or_respawn_frame(&mut self) {
        if !self.want_frame {
            return;
        }
        if self.frame_alive && !self.frame_closing {
            self.frame_show_idle();
        } else {
            let config = self.frame_config();
            self.clear_strips();
            self.welcome_visible = config.show_welcome;
            spawn_frame_thread(self.tx.clone(), config);
        }
    }

    fn on_frame_event(&mut self, event: FrameEvent) -> bool {
        // Toolbar position is remembered from every event (the
        // persisted write happens on ToolbarMoved / settled
        // intents); the region is only noted where confirmed —
        // a PresetChanged carries the applied size in its event
        // but only the following RegionChanged confirms it.
        self.shell.toolbar_position = Some(event.toolbar_position);
        match event.intent {
            FrameIntent::Record => {
                // Delayed start already counted down in the
                // frame; never delay again here.
                self.note_region(event.region);
                self.region_confirmed = true;
                self.shell.region = Some(event.region);
                self.persist_shell();
                self.start_recording(event.region);
            }
            FrameIntent::Pause => self.pause(),
            FrameIntent::Resume => self.resume(),
            FrameIntent::Stop => {
                // Not optimistic: begin_encode answers with the
                // Encoding morph (before any save dialogue), or
                // the settled state is answered here.
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                    if matches!(self.phase, Phase::Recording | Phase::Paused) {
                        // Stop failed inside begin_encode; the
                        // take is still running.
                        self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                    }
                } else {
                    self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                }
            }
            FrameIntent::Cancel => self.on_cancel_intent(event.state),
            FrameIntent::Close => {
                self.pending_region_size = None;
                self.clear_strips();
                self.frame_closing = true;
                self.persist_shell();
                return self.on_frame_close();
            }
            FrameIntent::RegionChanged => {
                // Frame-confirmed region: any pending preset is
                // now applied or superseded by this region.
                self.pending_region_size = None;
                self.note_region(event.region);
                self.region_confirmed = true;
                self.shell.region = Some(event.region);
                // Drags stream region changes; coalesce writes
                // (flushed by the run loop / settled intents).
                self.shell_dirty = true;
                if self.last_shell_write.elapsed() >= Duration::from_millis(500) {
                    self.persist_shell();
                }
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    if let Some(session) = &mut self.session {
                        let crop = source_relative_crop(session, event.region);
                        session.set_crop(crop);
                    }
                }
            }
            FrameIntent::PresetChanged { width, height } => {
                // Requested size only: keep the confirmed region
                // (and snapshot size) untouched until the
                // RegionChanged that follows reports the size
                // actually applied after clamping. Record
                // rejects while this is pending, so unconfirmed
                // dimensions can never start a take.
                if validate_region_size(width, height).is_ok() {
                    self.pending_region_size = Some(((width, height), Instant::now()));
                }
            }
            FrameIntent::ModeChanged(mode) => {
                // Region is untouched here: full-screen / window
                // pick / drag-select confirm theirs through the
                // RegionChanged that follows, and the seed region
                // behind a startup drag-select must never become
                // a restored region by a mode change alone.
                let mut candidate = self.shell;
                candidate.mode = mode;
                if let Err(message) = self.persist_shell_candidate(candidate) {
                    self.report_error(&format!("capture mode not saved: {message}"));
                    self.sync_toolbar_settings();
                }
            }
            FrameIntent::FpsChanged(fps) => {
                self.apply_toolbar_setting(|patch| patch.fps = Some(fps));
            }
            FrameIntent::QualityChanged(choice) => {
                self.apply_toolbar_setting(|patch| {
                    patch.quality = Some(quality_name(quality_from_choice(choice)).to_string());
                });
            }
            FrameIntent::CursorChanged(cursor) => {
                self.apply_toolbar_setting(|patch| patch.cursor_enabled = Some(cursor));
            }
            FrameIntent::DelayChanged(delay_secs) => {
                let mut candidate = self.shell;
                candidate.delay_secs = croploop_frame::normalise_delay(delay_secs);
                if let Err(message) = self.persist_shell_candidate(candidate) {
                    self.report_error(&format!("delayed start not saved: {message}"));
                    self.sync_toolbar_settings();
                }
            }
            FrameIntent::Gear | FrameIntent::OpenSettings => {
                self.persist_shell();
                self.show_view(UiView::Settings);
            }
            FrameIntent::WelcomeDismissed { dont_show_again } => {
                self.welcome_dismissed = true;
                // The frame hid the strip before emitting this;
                // an open panel re-anchors against the row.
                self.note_welcome_strip(false);
                if dont_show_again {
                    if let Err(message) = self.set_onboarding_seen(true) {
                        self.report_error(&format!("welcome preference not saved: {message}"));
                        // Show the prompt again so the choice can
                        // be retried rather than silently lost.
                        self.welcome_dismissed = false;
                        if let Some(frame) = &self.frame {
                            frame.set_welcome_prompt(true);
                        }
                        self.note_welcome_strip(true);
                    }
                }
            }
            FrameIntent::SelectionCancelled => {
                // Previous region/mode already restored by the
                // frame (a ModeChanged precedes this when the
                // mode reverted); note the restored region.
                self.note_region(event.region);
                if self.shell.region.is_some() {
                    self.region_confirmed = true;
                    self.shell.region = Some(event.region);
                    self.persist_shell();
                }
            }
            FrameIntent::ToolbarMoved { x, y } => {
                self.shell.toolbar_position = Some((x, y));
                self.persist_shell();
                // An expanded panel follows the toolbar it is
                // attached to (reported at drag end, so it snaps
                // to the dropped position).
                self.reposition_panel_if_open();
            }
            FrameIntent::FrameClicked => {}
        }
        true
    }

    /// Cancel means different things by phase: countdown cancel
    /// (frame already back to Idle), encoding cancel (not
    /// optimistic — the toolbar stays in Encoding until the
    /// encode settles and the result panel offers Retry/Discard),
    /// or discard a recording in progress.
    fn on_cancel_intent(&mut self, frame_state: FrameState) {
        if frame_state == FrameState::Countdown {
            // Nothing started; make sure no stale morph remains.
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        if self.encoding {
            if let Some(cancel) = self.cancel_slot.lock().expect("cancel slot lock").as_ref() {
                cancel.store(true, Ordering::SeqCst);
            }
            // Answer only once on_encode_done settles the state.
            return;
        }
        if matches!(self.phase, Phase::Recording | Phase::Paused) {
            self.cancel_recording();
            return;
        }
        // Encoding phase without a running encode (save dialogue
        // queued this behind it, since settled): answer with the
        // current morph so the toolbar cannot stick.
        self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
    }

    fn on_frame_close(&mut self) -> bool {
        match self.phase {
            Phase::Recording | Phase::Paused => {
                // Stop-and-save, show the result, then quit when it
                // closes (the frame window is already destroyed by
                // its own Close handling).
                self.quit_after_result_close = true;
                self.begin_encode();
                true
            }
            Phase::Encoding | Phase::Result => {
                // Quit when the panel collapses; if it is not
                // open (result retained after closing it), quit
                // now rather than lingering invisibly.
                if self.phase == Phase::Encoding
                    || self.snapshot.lock().expect("snapshot lock").window_open
                {
                    self.quit_after_result_close = true;
                    true
                } else {
                    self.quit();
                    false
                }
            }
            Phase::Idle => {
                // A cancelled/failed take may still be showing in
                // the panel; let the user finish with it,
                // then quit on window close.
                let window_open = self.snapshot.lock().expect("snapshot lock").window_open;
                if window_open && (self.last_spool.is_some() || self.last_result.is_some()) {
                    self.quit_after_result_close = true;
                    true
                } else {
                    self.quit();
                    false
                }
            }
        }
    }

    /// Panel collapse (Esc / collapse button). Returns false
    /// when the app should quit. Collapsing never deletes
    /// a take: the spool/result stay in the snapshot and are
    /// shown again on reopen (and offered for recovery after a
    /// restart). "Done" / Record again / Delete are the explicit
    /// discard paths.
    fn close_main_window(&mut self) -> bool {
        match close_action(
            self.encoding,
            self.frame_alive && !self.frame_closing,
            self.quit_after_result_close,
        ) {
            CloseAction::KeepForEncoding => {
                // No live toolbar to carry progress + Cancel;
                // keep the panel expanded as the only surface.
                self.show_view(UiView::Result);
                true
            }
            CloseAction::DestroyWindow => {
                destroy_main_window(&self.app, &self.snapshot);
                // The take is retained and may still be recording
                // or paused: re-show the frame in that state, not
                // Idle (which would unlock resize and remove
                // pause/stop while capture continues).
                self.frame_show_current();
                true
            }
            CloseAction::Quit => {
                self.quit_after_result_close = false;
                destroy_main_window(&self.app, &self.snapshot);
                self.quit();
                false
            }
        }
    }

    fn quit(&mut self) {
        self.persist_shell();
        self.stop_hotkeys();
        self.quitting.store(true, Ordering::SeqCst);
        self.app.exit(0);
    }

    /// Start a take on a frame-confirmed region. Record is
    /// optimistic in the frame, so every rejection here corrects
    /// the toolbar morph (and toasts the reason); the unsaved-
    /// take guard answers Idle explicitly.
    fn start_recording(&mut self, region: Region) {
        if self.encoding
            || matches!(
                self.phase,
                Phase::Recording | Phase::Paused | Phase::Encoding
            )
        {
            // Phase::Encoding covers the ask-before-saving
            // dialogue, where no encode runs yet: starting a new
            // take then would discard the finished, unsaved one.
            self.report_error("already recording or encoding; Record ignored");
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        if self.want_frame && (!self.frame_alive || self.frame_closing) {
            // Never capture a retained region with no visible
            // frame (closed mid-take, or a Record intent queued
            // behind its close): there would be no pause/stop
            // surface. The old take is left untouched; Record
            // again reopens the frame explicitly.
            self.report_error(
                "the frame is closed — use Record again to reopen it before recording",
            );
            self.show_view(UiView::Result);
            return;
        }
        if self.want_frame && !self.region_confirmed {
            // Startup drag-select has not produced a region yet:
            // the seed region must never be captured unselected.
            self.report_error("drag to select an area first, then press Record");
            self.frame_set_toolbar_state(ToolbarState::Idle);
            if let Some(frame) = &self.frame {
                frame.start_drag_select();
            }
            return;
        }
        if let Some(((width, height), requested_at)) = self.pending_region_size {
            if pending_region_expired(requested_at, Instant::now()) {
                // Confirmation never arrived (frame dropped the
                // request); the confirmed region is safe to use.
                self.pending_region_size = None;
            } else {
                // A preset resize is unconfirmed: starting now
                // could use dimensions the frame has not applied
                // or clamped. Reject (old take untouched) and
                // re-ask after restoring the frame state, in case
                // the frame dropped the first request because its
                // toolbar had already switched to Recording.
                self.report_error("applying the new region size — press Record again in a moment");
                self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                if self.frame_alive && !self.frame_closing {
                    if let Some(frame) = &self.frame {
                        frame.set_region_size(width, height);
                    }
                }
                return;
            }
        }
        if record_would_discard_unsaved_take(
            self.last_spool.as_ref().is_some_and(|p| p.exists()),
            self.last_result.is_some(),
        ) {
            // Unsaved take (cancelled/failed encode or cancelled
            // save dialogue): Record must never discard it, even
            // when the intent was queued behind the dialogue and
            // arrives after cancellation restored the Idle phase.
            self.report_error(
                "unsaved recording kept — Retry to save it, or use Record again / Delete to discard it",
            );
            // Correct the optimistic Recording morph back to
            // Idle (the toast above carries the reason).
            self.frame_set_toolbar_state(ToolbarState::Idle);
            self.show_view(UiView::Result);
            return;
        }
        if self.session.is_some() {
            // Record pressed while a finished take exists:
            // discard its spool (the GIF remains) and fall
            // through to a fresh recording.
            if self.phase == Phase::Result {
                self.discard_result_spool();
            } else if let Some(session) = &mut self.session {
                let _ = session.discard_take();
            }
            self.session = None;
            self.phase = Phase::Idle;
        }
        // The toolbar/rectangle are the recording surface (live
        // seconds + size estimate there). Close the webview if
        // it was showing the take/welcome; leave the gear panel
        // if the user is in settings/help/diagnostics/recovery
        // so unsaved edits are not thrown away.
        {
            let snap = self.snapshot.lock().expect("snapshot lock");
            if snap.window_open && matches!(snap.current_view, UiView::Result | UiView::Welcome) {
                drop(snap);
                destroy_main_window(&self.app, &self.snapshot);
            }
        }
        self.set_encode_status(EncodeStatus::Idle, None);

        let save_dir = self
            .settings
            .save_dir
            .clone()
            .unwrap_or_else(default_save_dir);
        // ask_first is honoured at encode time (begin_encode):
        // the save dialog chooses the output path after Stop, so
        // cancelling it keeps the spool for a retry.
        let config = SessionConfig {
            fps: self.settings.fps,
            quality: self.settings.quality,
            save_dir,
            spool_dir: self.spool_dir.clone(),
            cursor_enabled: self.settings.cursor_enabled,
            click_highlights: self.settings.click_highlights,
            ..SessionConfig::default()
        };
        let event_tx = self.tx.clone();
        let mut session = RecordSession::new(
            config,
            new_backend(),
            Box::new(move |event| {
                let _ = event_tx.send(ControllerCmd::Session(event));
            }),
        );
        if let Err(e) = session.start(region) {
            let message = format!("could not start recording: {e}");
            self.set_encode_status(EncodeStatus::Failed, Some(message.clone()));
            self.report_error(&message);
            self.frame_set_toolbar_state(ToolbarState::Idle);
            self.show_view(UiView::Result);
            return;
        }
        // The backend now knows its monitor; convert the frame's
        // screen region to the source-relative crop (size unchanged)
        // and keep the frame itself out of the capture.
        let crop = source_relative_crop(&session, region);
        session.set_crop(crop);
        // All three shell windows stay out of the capture (they
        // also ask for exclusion themselves; this is the
        // app-side guarantee at record start).
        for hwnd in [self.frame_hwnd, self.toolbar_hwnd, self.overlay_hwnd] {
            win::exclude_frame_from_capture(hwnd);
        }
        self.last_spool = session.spool_path().map(Path::to_path_buf);
        self.last_result = None;
        self.clear_smaller_copy();
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.result = None;
            snap.elapsed_ms = 0;
            snap.frames_done = 0;
            snap.frames_total = 0;
            snap.hotkey_error = None;
            snap.backend_name = session.backend().name().to_string();
            snap.border_status = border_status_text(session.backend().border_status()).to_string();
            let source = session.backend().source_info();
            snap.source_summary = format!(
                "{}x{}{}{}",
                source.width,
                source.height,
                if source.hdr { ", HDR" } else { "" },
                source
                    .color_space
                    .as_deref()
                    .map(|cs| format!(", {cs}"))
                    .unwrap_or_default(),
            );
        }
        self.session = Some(session);
        self.phase = Phase::Recording;
        // A live new take supersedes any earlier frame close:
        // closing its result must not quit the app.
        self.quit_after_result_close = false;
        self.frame_set_toolbar_state(ToolbarState::Recording);
        if let Some(frame) = &self.frame {
            frame.set_elapsed(0);
            frame.set_size_estimate(None);
            frame.set_selection_visible(true);
        }
        self.push_toolbar_clock();
        // The Record click may still be held; seed the poller so
        // it is not the take's first highlight.
        self.click_poller.reset();
        self.start_hotkeys();
    }

    fn pause(&mut self) {
        if self.phase != Phase::Recording {
            // Correct the optimistic Paused morph.
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        if let Some(session) = &mut self.session {
            match session.pause() {
                Ok(()) if session.state() == SessionState::Encoding => {
                    // Cap hit while flushing the held frame; the
                    // CapStop event is queued too, begin_encode is
                    // guarded against running twice and answers
                    // the toolbar with Encoding.
                    self.begin_encode();
                }
                Ok(()) => {
                    self.phase = Phase::Paused;
                    self.frame_set_toolbar_state(ToolbarState::Paused);
                    // Frozen clock + estimate on toolbar/rectangle.
                    self.push_toolbar_clock();
                }
                Err(e) => {
                    self.report_error(&format!("pause failed: {e}"));
                    self.frame_set_toolbar_state(ToolbarState::Recording);
                }
            }
        }
    }

    fn resume(&mut self) {
        if self.phase != Phase::Paused {
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        if let Some(session) = &mut self.session {
            match session.resume() {
                Ok(()) => {
                    self.phase = Phase::Recording;
                    self.frame_set_toolbar_state(ToolbarState::Recording);
                    self.push_toolbar_clock();
                    self.click_poller.reset();
                }
                Err(e) => {
                    self.report_error(&format!("resume failed: {e}"));
                    self.frame_set_toolbar_state(ToolbarState::Paused);
                }
            }
        }
    }

    fn cancel_recording(&mut self) {
        if !matches!(self.phase, Phase::Recording | Phase::Paused) {
            return;
        }
        self.stop_hotkeys();
        if let Some(session) = &mut self.session {
            if let Err(e) = session.cancel_discard() {
                eprintln!("croploop: cancel_discard failed: {e}");
            }
        }
        self.session = None;
        self.last_spool = None;
        self.clear_smaller_copy();
        self.phase = Phase::Idle;
        self.snapshot.lock().expect("snapshot lock").elapsed_ms = 0;
        self.set_encode_status(EncodeStatus::Idle, None);
        if let Some(frame) = &self.frame {
            frame.set_elapsed(0);
            frame.set_size_estimate(None);
        }
        self.frame_show_idle();
    }

    fn start_hotkeys(&mut self) {
        self.stop_hotkeys();
        self.hotkeys = win::start_hotkeys(
            &self.settings.pause_hotkey,
            &self.settings.stop_hotkey,
            self.tx.clone(),
        );
    }

    fn stop_hotkeys(&mut self) {
        if let Some(control) = self.hotkeys.take() {
            win::stop_hotkeys(control);
        }
    }

    /// Ask-first save dialog: returns the chosen GIF path, or
    /// `None` when the user cancelled (caller keeps the spool and
    /// shows the cancelled/retry state). When ask-first is off,
    /// returns the auto-save path so callers share one flow.
    fn choose_output_path(&mut self) -> Option<PathBuf> {
        let save_dir = self
            .settings
            .save_dir
            .clone()
            .unwrap_or_else(default_save_dir);
        let suggested = auto_save_path(&save_dir, SystemTime::now());
        if !self.settings.ask_first {
            return Some(suggested);
        }
        let name = suggested
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "CropLoop.gif".to_string());
        // The dialogue is modal on the controller thread;
        // recording has already stopped by the time this runs,
        // the toolbar is locked in its Encoding morph, and frame
        // intents queue harmlessly behind it (guards re-check
        // them afterwards). The dialogue is owned by the
        // toolbar, or by no window when
        // the shell is closing (its handles are being destroyed).
        let dialog_parent = if self.frame_alive && !self.frame_closing {
            self.toolbar_hwnd
        } else {
            0
        };
        win::save_gif_dialog(dialog_parent, &save_dir, &name)
    }

    /// Stop (if still recording) and encode on a worker thread.
    /// Safety-stop / cap / source-lost arrive here with the session
    /// already finalized to Encoding by the session itself.
    fn begin_encode(&mut self) {
        if self.encoding || self.session.is_none() {
            // Still answer a non-optimistic Stop with the
            // settled morph so the toolbar cannot stick.
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        if !matches!(
            self.session.as_ref().map(|s| s.state()),
            Some(SessionState::Recording | SessionState::Paused | SessionState::Encoding)
        ) {
            self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
            return;
        }
        self.stop_hotkeys();
        // Freeze the result-card clock at the recorded duration;
        // the session wall clock keeps running after Stop.
        if let Some(session) = &self.session {
            if matches!(
                session.state(),
                SessionState::Recording | SessionState::Paused
            ) {
                self.snapshot.lock().expect("snapshot lock").elapsed_ms =
                    session.elapsed().as_millis() as u64;
            }
        }
        let needs_stop = self
            .session
            .as_ref()
            .map(|s| matches!(s.state(), SessionState::Recording | SessionState::Paused))
            .unwrap_or(false);
        if needs_stop {
            if let Some(session) = &mut self.session {
                if let Err(e) = session.stop() {
                    self.report_error(&format!("stop failed: {e}"));
                    // Answer the non-optimistic Stop: the take is
                    // still in its previous phase.
                    self.frame_set_toolbar_state(toolbar_state_for_phase(self.phase));
                    return;
                }
            }
        }
        if let Some(session) = &self.session {
            self.last_spool = session.spool_path().map(Path::to_path_buf);
        }
        // Publish the frozen clock in a non-recording phase
        // before the ask-first dialog blocks this thread:
        // otherwise the frontend keeps interpolating the elapsed
        // clock from the last "recording" snapshot for as long
        // as the dialog is open. Cancelling below moves to Idle;
        // choosing a path spawns the encode from Encoding.
        self.phase = Phase::Encoding;
        self.sync_snapshot();
        // Answer Stop (and safety/cap/source-lost stops) with the
        // Encoding morph before any dialogue blocks this thread:
        // rectangle hides, toolbar shows progress + Cancel and
        // stays locked while the dialogue is open.
        self.frame_set_toolbar_state(ToolbarState::Encoding);
        if let Some(frame) = &self.frame {
            frame.set_encoding_progress(None);
            frame.set_selection_visible(false);
        }
        // Ask-first: choose the output path now that the spool is
        // closed. Cancelling keeps the spool; the result view
        // shows the cancelled state with Retry (which asks again).
        // The cancelled state is stored in the snapshot before the
        // panel is shown, so a fresh webview renders it from its
        // first fetch (beta.1 lost this as a one-shot event).
        if self.settings.ask_first {
            match self.choose_output_path() {
                Some(path) => {
                    if let Some(session) = &mut self.session {
                        session.set_output_path(Some(path));
                    }
                }
                None => {
                    self.phase = Phase::Idle;
                    self.frame_set_toolbar_state(ToolbarState::Idle);
                    self.set_encode_status(EncodeStatus::Cancelled, None);
                    self.show_view(UiView::Result);
                    emit_to_main(&self.app, "encode-cancelled", ());
                    self.frame_show_idle();
                    return;
                }
            }
        }
        // Phase and toolbar already Encoding (published above,
        // pre-dialogue); begin_encoding keeps that morph.
        let session = self.session.take().expect("session checked above");
        self.spawn_session_encode(session, EncodeKind::Fresh);
    }

    fn spawn_session_encode(&mut self, session: RecordSession<Backend>, kind: EncodeKind) {
        if !matches!(kind, EncodeKind::Reexport(_)) {
            // A fresh / retry encode supersedes any earlier
            // smaller-copy outcome.
            self.clear_smaller_copy();
        }
        let cancel = self.begin_encoding();
        let app = self.app.clone();
        let snapshot = self.snapshot.clone();
        let tx = self.tx.clone();
        let frame = self.frame.clone();
        std::thread::Builder::new()
            .name("croploop-encode".into())
            .spawn(move || {
                let mut session = session;
                let mut progress = progress_reporter(&app, &snapshot, &cancel, frame.as_ref());
                let result = match kind {
                    EncodeKind::Fresh | EncodeKind::Retry => session.encode(&mut progress),
                    EncodeKind::Reexport(mode) => session.reexport_smaller(mode, &mut progress),
                };
                let outcome = encode_outcome(result, &cancel);
                let _ = tx.send(ControllerCmd::EncodeDone {
                    session: Some(Box::new(session)),
                    outcome,
                });
            })
            .expect("spawn encode worker");
    }

    /// Encode a spool file directly (recovery, or re-export/retry
    /// when no session object exists).
    fn spawn_file_encode(&mut self, spool: PathBuf, out: PathBuf, quality: Quality, thin: bool) {
        // Recovery / file retry: not a smaller copy, and any
        // earlier copy outcome belongs to a superseded take.
        self.clear_smaller_copy();
        let cancel = self.begin_encoding();
        let app = self.app.clone();
        let snapshot = self.snapshot.clone();
        let tx = self.tx.clone();
        let frame = self.frame.clone();
        std::thread::Builder::new()
            .name("croploop-encode".into())
            .spawn(move || {
                let mut progress = progress_reporter(&app, &snapshot, &cancel, frame.as_ref());
                let result = encode_spool_file(&spool, &out, quality, thin, &mut progress);
                let outcome = encode_outcome(result, &cancel);
                let _ = tx.send(ControllerCmd::EncodeDone {
                    session: None,
                    outcome,
                });
            })
            .expect("spawn encode worker");
    }

    /// Mark encoding active, reset progress, publish the cancel
    /// flag, and put the toolbar in its Encoding morph (progress
    /// and Cancel there; rectangle hidden). Encoding is
    /// toolbar-only (beta.6): with a live toolbar a result /
    /// welcome panel is destroyed so nothing duplicates the
    /// toolbar strip, and the compact result card expands from
    /// the toolbar when the encode settles. A gear panel is
    /// kept, like at recording-start, so unsaved settings edits
    /// are not discarded (the snapshot draft backup covers a
    /// later collapse). With no live toolbar the panel is the
    /// only progress / Cancel surface and is shown / kept for
    /// that (see `begin_encoding_panel`).
    fn begin_encoding(&mut self) -> Arc<AtomicBool> {
        self.encoding = true;
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.encoding = true;
            snap.encode_status = EncodeStatus::Encoding;
            snap.encode_error = None;
            snap.frames_done = 0;
            snap.frames_total = 0;
        }
        self.frame_set_toolbar_state(ToolbarState::Encoding);
        if let Some(frame) = &self.frame {
            frame.set_encoding_progress(None);
            frame.set_selection_visible(false);
        }
        self.note_toolbar_availability();
        let panel = {
            let snap = self.snapshot.lock().expect("snapshot lock");
            begin_encoding_panel(
                self.toolbar_available(),
                snap.window_open,
                snap.current_view,
            )
        };
        match panel {
            BeginEncodingPanel::Destroy => destroy_main_window(&self.app, &self.snapshot),
            BeginEncodingPanel::Keep => {}
            BeginEncodingPanel::ShowResult => self.show_view(UiView::Result),
        }
        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel_slot.lock().expect("cancel slot lock") = Some(cancel.clone());
        cancel
    }

    fn on_encode_done(
        &mut self,
        session: Option<Box<RecordSession<Backend>>>,
        outcome: EncodeOutcome,
    ) {
        self.encoding = false;
        *self.cancel_slot.lock().expect("cancel slot lock") = None;
        // Settle the non-optimistic encoding Cancel / Stop: the
        // toolbar returns to Idle and the rectangle reappears
        // behind the result panel (frame_show_idle below).
        if let Some(frame) = &self.frame {
            frame.set_encoding_progress(None);
        }
        if let Some(session) = session {
            self.session = Some(*session);
        }
        match outcome {
            EncodeOutcome::Finished(mut info) => {
                // Settle a pending smaller copy outside the
                // webview: record its outcome for the recreated
                // result card to restore (explanation + mode no
                // longer offered when it did not shrink), and
                // stamp the producing mode on an adopted copy
                // so gentle is never offered again on it. A
                // copy that did not shrink keeps the producing
                // mode of the GIF that remains current.
                {
                    let mut snap = self.snapshot.lock().expect("snapshot lock");
                    if let Some(pending) = snap.smaller_copy.clone() {
                        if pending.status == SmallerCopyStatus::Pending {
                            let previous_mode = self
                                .last_result
                                .as_ref()
                                .filter(|previous| previous.gif_path == info.gif_path)
                                .and_then(|previous| previous.smaller_mode)
                                .or(info.smaller_mode);
                            match settled_smaller_mode(&pending, previous_mode, &info) {
                                Some((outcome, mode)) => {
                                    info.smaller_mode = mode;
                                    if let Some(copy) = &mut snap.smaller_copy {
                                        copy.status = outcome;
                                    }
                                }
                                // Not this copy's recording: the
                                // pending record is obsolete.
                                None => snap.smaller_copy = None,
                            }
                        }
                    }
                }
                allow_gif_asset(&self.app, Path::new(&info.gif_path));
                self.last_spool = Some(PathBuf::from(&info.spool_path));
                self.last_result = Some(info.clone());
                {
                    let mut snap = self.snapshot.lock().expect("snapshot lock");
                    snap.encoding = false;
                    snap.frames_done = snap.frames_total;
                    snap.elapsed_ms = info.duration_ms;
                    snap.result = Some(info.clone());
                }
                self.phase = Phase::Result;
                self.set_encode_status(EncodeStatus::Ready, None);
                self.show_view(UiView::Result);
                emit_to_main(&self.app, "encode-finished", info);
                // Toolbar idle, rectangle visible behind the result panel.
                self.frame_show_idle();
            }
            EncodeOutcome::Cancelled => {
                // A cancelled smaller copy proves nothing about
                // shrinking: drop its pending record so the mode
                // stays offered, with no outcome to restore.
                self.clear_smaller_copy();
                // Spool is kept; retry_encode / re-export still work.
                // Status is snapshot state, and the panel is shown
                // even if the user had closed it mid-encode path.
                self.snapshot.lock().expect("snapshot lock").encoding = false;
                self.phase = if self.last_result.is_some() {
                    Phase::Result
                } else {
                    Phase::Idle
                };
                self.set_encode_status(EncodeStatus::Cancelled, None);
                self.show_view(UiView::Result);
                emit_to_main(&self.app, "encode-cancelled", ());
                self.frame_show_idle();
            }
            EncodeOutcome::Failed(message) => {
                // As for a cancelled copy: no outcome, the mode
                // stays offered.
                self.clear_smaller_copy();
                self.snapshot.lock().expect("snapshot lock").encoding = false;
                self.phase = if self.last_result.is_some() {
                    Phase::Result
                } else {
                    Phase::Idle
                };
                let message = format!("encode failed: {message}");
                self.set_encode_status(EncodeStatus::Failed, Some(message.clone()));
                self.report_error(&message);
                self.show_view(UiView::Result);
                self.frame_show_idle();
            }
        }
    }

    fn on_session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::StateChanged(state) => match state {
                // Mirror only while the controller phase agrees:
                // queued events must not resurrect a morph after
                // Stop/encode settled it. Encoding/Result are
                // driven by begin_encode/on_encode_done.
                SessionState::Recording if self.phase == Phase::Recording => {
                    self.frame_set_toolbar_state(ToolbarState::Recording)
                }
                SessionState::Paused if self.phase == Phase::Paused => {
                    self.frame_set_toolbar_state(ToolbarState::Paused)
                }
                SessionState::Idle if self.phase == Phase::Idle => {
                    self.frame_set_toolbar_state(ToolbarState::Idle)
                }
                _ => {}
            },
            SessionEvent::CapWarning { bytes, cap } => {
                self.report_error(&format!(
                        "recording is approaching the size cap ({} of {} MiB); it will stop and save automatically",
                        bytes / (1024 * 1024),
                        cap / (1024 * 1024)
                    ),
                );
            }
            SessionEvent::SafetyStop => {
                eprintln!("croploop: max duration reached; stopping and saving");
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                }
            }
            SessionEvent::CapStop => {
                eprintln!("croploop: spool cap reached; stopping and saving");
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                }
            }
            SessionEvent::SourceLost(message) => {
                self.report_error(&format!(
                    "capture source lost ({message}); saving the take so far"
                ));
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                }
            }
            SessionEvent::SpoolStop(message) => {
                self.report_error(&format!(
                    "recording stopped ({message}); saving the take so far"
                ));
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                }
            }
            SessionEvent::EncodeProgress {
                frames_done,
                frames_total,
            } => {
                // The worker's progress closure also reports; this
                // keeps the snapshot correct if events arrive first.
                let mut snap = self.snapshot.lock().expect("snapshot lock");
                snap.frames_done = frames_done;
                snap.frames_total = frames_total;
            }
            SessionEvent::EncodeFinished(take) => {
                // Snapshot only; EncodeDone emits encode-finished
                // once the session is back with the controller.
                let info = ResultInfo::from(&take);
                allow_gif_asset(&self.app, Path::new(&info.gif_path));
                self.snapshot.lock().expect("snapshot lock").result = Some(info);
            }
            SessionEvent::EncodeCancelled => {
                eprintln!("croploop: encode cancelled; spool kept");
            }
            SessionEvent::Error(message) => {
                self.report_error(&message);
                if self.phase != Phase::Idle
                    && self
                        .session
                        .as_ref()
                        .map(|s| s.state() == SessionState::Idle)
                        .unwrap_or(false)
                {
                    // e.g. source lost before any frame: session
                    // discarded the empty spool itself. Show why
                    // in the result view instead of vanishing.
                    self.phase = Phase::Idle;
                    self.stop_hotkeys();
                    self.session = None;
                    self.last_spool = None;
                    self.set_encode_status(EncodeStatus::Failed, Some(message));
                    self.show_view(UiView::Result);
                    self.frame_show_idle();
                }
            }
        }
    }

    /// Delete the current take's spool only (GIF remains). Used by
    /// the explicit Done / Record again actions: after this,
    /// re-export is no longer possible. Merely closing the main
    /// window does not call this, so reopening keeps the take.
    fn discard_result_spool(&mut self) {
        // The take is being finished / superseded; its
        // smaller-copy outcome goes with it.
        self.clear_smaller_copy();
        let spool = self
            .last_result
            .as_ref()
            .map(|r| PathBuf::from(&r.spool_path))
            .or_else(|| self.last_spool.clone());
        if let Some(spool) = spool {
            if let Err(e) = std::fs::remove_file(&spool) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("croploop: deleting spool {} failed: {e}", spool.display());
                }
            }
        }
        self.last_spool = None;
        self.last_result = None;
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.result = None;
            snap.elapsed_ms = 0;
        }
        self.set_encode_status(EncodeStatus::Idle, None);
    }

    /// After Done / Record again / Delete: back to the frame-only
    /// idle state (webview destroyed), or to settings where there
    /// is no frame to fall back to.
    fn finish_take_window(&mut self) {
        if self.want_frame {
            destroy_main_window(&self.app, &self.snapshot);
        } else {
            self.show_view(UiView::Settings);
        }
    }

    fn record_again(&mut self) {
        if matches!(
            self.phase,
            Phase::Recording | Phase::Paused | Phase::Encoding
        ) {
            return;
        }
        if self.encoding {
            self.report_error("encoding in progress; cancel it before recording again");
            return;
        }
        self.quit_after_result_close = false;
        self.discard_result_spool();
        self.session = None;
        self.phase = Phase::Idle;
        self.finish_take_window();
        self.show_or_respawn_frame();
    }

    /// Returns false when the app should quit (frame was closed
    /// earlier and this was the last window).
    fn close_result(&mut self) -> bool {
        if matches!(self.phase, Phase::Recording | Phase::Paused) {
            return true;
        }
        if self.encoding {
            // Encoding is toolbar-only; Done cannot discard the
            // take mid-encode, and no panel should reopen.
            if self.frame_alive && !self.frame_closing {
                destroy_main_window(&self.app, &self.snapshot);
            }
            return true;
        }
        self.discard_result_spool();
        self.session = None;
        self.phase = Phase::Idle;
        if self.quit_after_result_close {
            self.quit_after_result_close = false;
            destroy_main_window(&self.app, &self.snapshot);
            self.quit();
            return false;
        }
        self.finish_take_window();
        self.frame_show_idle();
        true
    }

    fn delete_take(&mut self) -> Result<(), String> {
        if matches!(
            self.phase,
            Phase::Recording | Phase::Paused | Phase::Encoding
        ) {
            return Err("recording or save dialogue in progress; finish it first".into());
        }
        if self.encoding {
            return Err("encoding in progress; cancel it before deleting".into());
        }
        let info = self
            .snapshot
            .lock()
            .expect("snapshot lock")
            .result
            .clone()
            .or_else(|| self.last_result.clone());
        // Session discard deletes GIF + spool when it owns the take;
        // file removal below covers recovered takes / leftovers.
        if let Some(session) = &mut self.session {
            if matches!(
                session.state(),
                SessionState::Encoding | SessionState::Result
            ) {
                let _ = session.discard_take();
            }
        }
        self.session = None;
        if let Some(info) = &info {
            for path in [&info.gif_path, &info.spool_path] {
                if let Err(e) = std::fs::remove_file(path) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("deleting {path} failed: {e}"));
                    }
                }
            }
        }
        // Cancelled/failed take with no GIF: delete its spool too.
        if info.is_none() {
            if let Some(spool) = self.last_spool.clone() {
                if let Err(e) = std::fs::remove_file(&spool) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("deleting {} failed: {e}", spool.display()));
                    }
                }
            }
        }
        self.last_result = None;
        self.last_spool = None;
        self.clear_smaller_copy();
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.result = None;
            // The take is gone; its frozen clock must not linger
            // on the result panel (discard_result_spool does the
            // same for Done / Record again).
            snap.elapsed_ms = 0;
        }
        self.set_encode_status(EncodeStatus::Idle, None);
        self.phase = Phase::Idle;
        self.quit_after_result_close = false;
        self.finish_take_window();
        self.show_or_respawn_frame();
        Ok(())
    }

    fn reexport_smaller(&mut self, mode: MakeSmallerMode) {
        if self.encoding || matches!(self.phase, Phase::Recording | Phase::Paused) {
            return;
        }
        if let Some(session) = self.session.take() {
            if session.state() == SessionState::Result {
                // Baseline outside the webview first: the panel
                // is normally destroyed for this encode, so the
                // pending record is how the outcome (and the
                // producing mode) reaches the recreated card.
                if let Some(baseline) = self
                    .last_result
                    .clone()
                    .or_else(|| self.snapshot.lock().expect("snapshot lock").result.clone())
                    .or_else(|| session.result().map(ResultInfo::from))
                {
                    self.note_smaller_copy_pending(mode, &baseline);
                }
                self.phase = Phase::Encoding;
                self.spawn_session_encode(session, EncodeKind::Reexport(mode));
                return;
            }
            self.session = Some(session);
        }
        // No session (recovered take): same copy semantics as
        // the session path — original kept, copy adopted only
        // when strictly smaller.
        if let Some(info) = self.last_result.clone() {
            self.note_smaller_copy_pending(mode, &info);
            self.phase = Phase::Encoding;
            self.spawn_smaller_file_encode(info, mode);
        } else {
            self.report_error("nothing to re-export");
        }
    }

    /// Make-smaller copy for a take with no session object.
    fn spawn_smaller_file_encode(&mut self, info: ResultInfo, mode: MakeSmallerMode) {
        let cancel = self.begin_encoding();
        let app = self.app.clone();
        let snapshot = self.snapshot.clone();
        let tx = self.tx.clone();
        let frame = self.frame.clone();
        std::thread::Builder::new()
            .name("croploop-encode".into())
            .spawn(move || {
                let mut progress = progress_reporter(&app, &snapshot, &cancel, frame.as_ref());
                let outcome = (|| -> EncodeOutcome {
                    let copy_path = match claim_smaller_copy_path(Path::new(&info.gif_path), mode) {
                        Ok(path) => path,
                        Err(e) => return EncodeOutcome::Failed(e.to_string()),
                    };
                    let encoded = encode_spool_file_with_settings(
                        Path::new(&info.spool_path),
                        &copy_path,
                        mode.settings(),
                        mode.quality_label(),
                        false,
                        &mut progress,
                    );
                    match encoded {
                        Ok(result) if result.size_bytes < info.size_bytes => {
                            let mut adopted = ResultInfo::from(&result);
                            adopted.source_width = info.source_width;
                            adopted.source_height = info.source_height;
                            adopted.duration_ms = info.duration_ms;
                            adopted.dropped_frames = info.dropped_frames;
                            EncodeOutcome::Finished(adopted)
                        }
                        Ok(_) => {
                            let _ = std::fs::remove_file(&copy_path);
                            EncodeOutcome::Finished(info)
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&copy_path);
                            encode_outcome(Err(e), &cancel)
                        }
                    }
                })();
                let _ = tx.send(ControllerCmd::EncodeDone {
                    session: None,
                    outcome,
                });
            })
            .expect("spawn encode worker");
    }

    /// Lock the toolbar in its Encoding morph while a modal
    /// save dialogue (Stop / Retry / recovery) blocks this
    /// thread: quick settings and Record are unavailable, and
    /// intents queued behind the dialogue are re-checked by the
    /// guards when it settles.
    fn lock_toolbar_for_dialogue(&mut self) {
        self.phase = Phase::Encoding;
        self.sync_snapshot();
        self.frame_set_toolbar_state(ToolbarState::Encoding);
        if let Some(frame) = &self.frame {
            frame.set_encoding_progress(None);
            frame.set_selection_visible(false);
        }
    }

    /// Release the dialogue lock after cancellation: back to the
    /// settled phase/morph, rectangle visible, take kept.
    fn settle_after_dialogue_cancel(&mut self) {
        self.phase = if self.last_result.is_some() {
            Phase::Result
        } else {
            Phase::Idle
        };
        self.frame_show_idle();
    }

    fn retry_encode(&mut self) {
        if self.encoding
            || matches!(
                self.phase,
                Phase::Recording | Phase::Paused | Phase::Encoding
            )
        {
            return;
        }
        if let Some(mut session) = self.session.take() {
            if session.state() == SessionState::Encoding {
                // Ask-first asks again on retry; cancelling keeps
                // the spool and the cancelled/retry state. Lock
                // the toolbar (Encoding morph) before the modal
                // dialogue blocks this thread, as in begin_encode;
                // a Record queued behind the dialogue is still
                // rejected afterwards by the unsaved-take guard.
                if self.settings.ask_first {
                    self.lock_toolbar_for_dialogue();
                    match self.choose_output_path() {
                        Some(path) => session.set_output_path(Some(path)),
                        None => {
                            self.session = Some(session);
                            self.settle_after_dialogue_cancel();
                            self.set_encode_status(EncodeStatus::Cancelled, None);
                            self.show_view(UiView::Result);
                            emit_to_main(&self.app, "encode-cancelled", ());
                            return;
                        }
                    }
                }
                self.phase = Phase::Encoding;
                self.spawn_session_encode(session, EncodeKind::Retry);
                return;
            }
            self.session = Some(session);
        }
        if let Some(spool) = self.last_spool.clone() {
            if spool.exists() {
                // Same dialogue locking as the session path above.
                self.lock_toolbar_for_dialogue();
                let Some(out) = self.choose_output_path() else {
                    self.settle_after_dialogue_cancel();
                    self.set_encode_status(EncodeStatus::Cancelled, None);
                    self.show_view(UiView::Result);
                    emit_to_main(&self.app, "encode-cancelled", ());
                    return;
                };
                self.phase = Phase::Encoding;
                self.spawn_file_encode(spool, out, self.settings.quality, false);
                return;
            }
        }
        let message = "no spool available to encode".to_string();
        self.set_encode_status(EncodeStatus::Failed, Some(message.clone()));
        self.report_error(&message);
        self.show_view(UiView::Result);
    }

    /// Recovery commands take a path from the webview; only ever
    /// act on `.clsp` files inside the spool cache dir, so a
    /// stray/compromised caller cannot encode or delete arbitrary
    /// files through them.
    fn validated_recovery_path(&self, spool_path: &Path) -> Option<PathBuf> {
        let canonical = spool_path.canonicalize().ok()?;
        let spool_dir = self.spool_dir.canonicalize().ok()?;
        if !canonical.starts_with(&spool_dir) {
            return None;
        }
        if canonical
            .extension()
            .map(|e| !e.eq_ignore_ascii_case("clsp"))
            .unwrap_or(true)
        {
            return None;
        }
        Some(canonical)
    }

    /// Start recovering a spool. The result is the actual
    /// outcome for the frontend's busy state: `Err` whenever
    /// recovery does not start (including a cancelled
    /// ask-before-saving dialogue, which keeps the offer), so
    /// the Recover/Discard buttons are released again.
    fn recover_take(&mut self, spool_path: PathBuf) -> Result<(), String> {
        let Some(spool_path) = self.validated_recovery_path(&spool_path) else {
            self.report_error("recovery path is not a CropLoop spool; ignored");
            return Err("recovery path is not a CropLoop spool".into());
        };
        if self.encoding
            || matches!(
                self.phase,
                Phase::Recording | Phase::Paused | Phase::Encoding
            )
        {
            self.report_error("busy; recovery encode not started");
            return Err("busy; recovery encode not started".into());
        }
        if recovery_would_discard_unsaved_take(
            self.last_spool.as_ref().is_some_and(|p| p.exists()),
            self.last_result.is_some(),
            self.last_spool
                .as_ref()
                .is_some_and(|p| same_spool_path(p, &spool_path)),
        ) {
            // Another take exists only as a spool (cancelled/
            // failed encode, cancelled save dialogue): recovery
            // replaces the shown take and would delete/orphan
            // that spool, its only copy. Reject before the save
            // dialogue so the offer stays listed and untouched;
            // Retry / Delete / Record again resolve it first.
            let message = "unsaved recording kept — Retry to save it, or use Record again / Delete to discard it before recovering another";
            self.report_error(message);
            return Err(message.into());
        }
        // Choose the output before consuming the recovery offer,
        // so cancelling the ask-first dialogue keeps the offer.
        // Lock the toolbar (Encoding morph) first, while the
        // modal dialogue blocks this thread; a Record queued
        // behind it cannot discard an unsaved take afterwards
        // (start_recording guard), cancelling releases the lock
        // and keeps the offer, and the offer itself is only
        // consumed once a path is chosen.
        self.lock_toolbar_for_dialogue();
        let Some(out) = self.choose_output_path() else {
            self.settle_after_dialogue_cancel();
            return Err("save dialogue cancelled; recording kept for recovery".into());
        };
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    self.settle_after_dialogue_cancel();
                    self.report_error(&format!("creating save folder failed: {e}"));
                    return Err(format!("creating save folder failed: {e}"));
                }
            }
        }
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .recovery
            .retain(|r| Path::new(&r.spool_path) != spool_path);
        // Recovering replaces any take currently shown; its spool
        // is discarded explicitly rather than orphaned.
        if self.last_result.is_some() {
            self.discard_result_spool();
            self.session = None;
        }
        self.last_spool = Some(spool_path.clone());
        self.last_result = None;
        self.snapshot.lock().expect("snapshot lock").result = None;
        self.phase = Phase::Encoding;
        self.spawn_file_encode(spool_path, out, self.settings.quality, false);
        Ok(())
    }

    fn discard_recovery(&mut self, spool_path: &Path) {
        let Some(validated) = self.validated_recovery_path(spool_path) else {
            self.report_error("recovery path is not a CropLoop spool; ignored");
            return;
        };
        let spool_path = &validated;
        self.snapshot
            .lock()
            .expect("snapshot lock")
            .recovery
            .retain(|r| Path::new(&r.spool_path) != spool_path);
        if let Err(e) = std::fs::remove_file(spool_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                self.report_error(&format!(
                    "deleting recovered spool {} failed: {e}",
                    spool_path.display()
                ));
            }
        }
    }

    /// Merge a field-scoped patch into the controller's current
    /// settings and persist the result. The merge happens here,
    /// serialised with every other settings writer on the
    /// controller thread, so a patch built from a stale snapshot
    /// (gear panel opened before a toolbar change) still cannot
    /// overwrite fields it does not own.
    fn save_settings_patch(&mut self, patch: SettingsPatch) -> Result<(), String> {
        let mut info = SettingsInfo::from(&self.settings);
        patch.apply_to(&mut info);
        self.save_settings(info)
    }

    fn save_settings(&mut self, info: SettingsInfo) -> Result<(), String> {
        let quality = parse_quality(&info.quality)
            .ok_or_else(|| format!("unknown quality {:?}", info.quality))?;
        let settings = Settings {
            fps: info.fps,
            quality,
            cursor_enabled: info.cursor_enabled,
            click_highlights: info.click_highlights,
            save_dir: info
                .save_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            pause_hotkey: info.pause_hotkey.trim().to_string(),
            stop_hotkey: info.stop_hotkey.trim().to_string(),
            ask_first: info.ask_first,
            // Onboarding state is owned by set_onboarding_seen
            // (welcome checkbox / settings toggle); a settings
            // form save must neither resurrect nor hide it.
            onboarding_seen: self.settings.onboarding_seen,
        };
        // Shared validation (session crate): fps, hotkeys distinct
        // and parseable, save folder absolute.
        settings.validate()?;
        // Fail here, with a clear message, rather than at encode
        // time: a save folder we cannot create is a settings error
        // the user can fix now.
        if let Some(dir) = &settings.save_dir {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("save folder {} cannot be created: {e}", dir.display()))?;
        }
        let path = settings_path().ok_or("no config directory on this system")?;
        settings
            .save(&path)
            .map_err(|e| format!("saving settings to {} failed: {e}", path.display()))?;
        // Applies from the next recording; a take in progress keeps
        // the config it started with (hotkeys included).
        self.settings = settings;
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.settings = SettingsInfo::from(&self.settings);
            // A draft that is exactly what was just saved is
            // no longer unsaved work; a newer draft typed while
            // the save was in flight is kept for restore.
            if snap.settings_draft.as_ref().is_some_and(|draft| {
                draft.matches_saved(&self.settings.pause_hotkey, &self.settings.stop_hotkey)
            }) {
                snap.settings_draft = None;
            }
        }
        Ok(())
    }

    fn set_onboarding_seen(&mut self, seen: bool) -> Result<(), String> {
        if self.settings.onboarding_seen == seen {
            return Ok(());
        }
        // Definitive outcome: in-memory state advances only once
        // the save has succeeded.
        let mut candidate = self.settings.clone();
        candidate.onboarding_seen = seen;
        let path = settings_path().ok_or("no config directory on this system")?;
        candidate
            .save(&path)
            .map_err(|e| format!("saving settings to {} failed: {e}", path.display()))?;
        self.settings = candidate;
        self.snapshot.lock().expect("snapshot lock").settings = SettingsInfo::from(&self.settings);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum EncodeKind {
    Fresh,
    Retry,
    Reexport(MakeSmallerMode),
}

/// Convert the frame's screen-space region to the capture source's
/// coordinate space: offset by the monitor origin, size unchanged.
fn source_relative_crop(session: &RecordSession<Backend>, region: Region) -> Region {
    #[cfg(windows)]
    {
        let monitor = session.backend().monitor_rect;
        Region::new(
            region.x - monitor.x,
            region.y - monitor.y,
            region.width,
            region.height,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = session;
        region
    }
}

/// Progress closure for encode workers: updates the snapshot,
/// pushes the fraction to the toolbar Encoding morph, emits
/// `encode-progress` to the webview if open (both throttled to
/// ~20/s plus the final tick), and returns false once
/// cancellation is requested.
fn progress_reporter(
    app: &AppHandle,
    snapshot: &Arc<Mutex<Snapshot>>,
    cancel: &Arc<AtomicBool>,
    frame: Option<&FrameHandle>,
) -> impl FnMut(u64, u64) -> bool {
    let app = app.clone();
    let snapshot = snapshot.clone();
    let cancel = cancel.clone();
    let frame = frame.cloned();
    let mut last_emit = Instant::now() - Duration::from_millis(100);
    move |frames_done, frames_total| {
        {
            let mut snap = snapshot.lock().expect("snapshot lock");
            snap.frames_done = frames_done;
            snap.frames_total = frames_total;
        }
        if frames_done >= frames_total || last_emit.elapsed() >= Duration::from_millis(50) {
            last_emit = Instant::now();
            if let Some(frame) = &frame {
                frame.set_encoding_progress(encode_progress_fraction(frames_done, frames_total));
            }
            emit_to_main(
                &app,
                "encode-progress",
                EncodeProgressPayload {
                    frames_done,
                    frames_total,
                },
            );
        }
        !cancel.load(Ordering::SeqCst)
    }
}

fn encode_outcome(
    result: Result<TakeResult, croploop_session::SessionError>,
    cancel: &Arc<AtomicBool>,
) -> EncodeOutcome {
    match result {
        Ok(take) => EncodeOutcome::Finished(ResultInfo::from(&take)),
        Err(_) if cancel.load(Ordering::SeqCst) => EncodeOutcome::Cancelled,
        Err(e) => EncodeOutcome::Failed(e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Platform helpers (Windows implementations + graceful stubs)
// ---------------------------------------------------------------------------

mod win {
    use super::*;

    #[cfg(windows)]
    pub struct HotkeyControl {
        stop: Arc<AtomicBool>,
        thread_id: Arc<std::sync::atomic::AtomicU32>,
    }
    #[cfg(not(windows))]
    #[allow(dead_code)]
    pub struct HotkeyControl;

    /// Register pause/stop hotkeys on a dedicated thread for the
    /// duration of a recording. Registration results (including
    /// conflicts with other apps) are reported back as
    /// `HotkeyStatus`; recording continues either way.
    #[cfg(windows)]
    pub fn start_hotkeys(
        pause_hotkey: &str,
        stop_hotkey: &str,
        tx: Sender<ControllerCmd>,
    ) -> Option<HotkeyControl> {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
            MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
        };
        use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY, WM_QUIT};

        const PAUSE_ID: i32 = 1;
        const STOP_ID: i32 = 2;

        let mut errors = Vec::new();
        let mut parse = |label: &str, text: &str| match parse_hotkey(text) {
            Some(hotkey) => Some(hotkey),
            None => {
                errors.push(format!("invalid {label} hotkey {text:?}; hotkey disabled"));
                None
            }
        };
        let pause = parse("pause", pause_hotkey);
        let stop = parse("stop", stop_hotkey);
        if pause.is_none() && stop.is_none() {
            let _ = tx.send(ControllerCmd::HotkeyStatus { errors });
            return None;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_id = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let control = HotkeyControl {
            stop: stop_flag.clone(),
            thread_id: thread_id.clone(),
        };
        std::thread::Builder::new()
            .name("croploop-hotkeys".into())
            .spawn(move || {
                thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
                let modifiers = |h: &croploop_session::Hotkey| {
                    let mut mods = MOD_NOREPEAT;
                    if h.ctrl {
                        mods |= MOD_CONTROL;
                    }
                    if h.alt {
                        mods |= MOD_ALT;
                    }
                    if h.shift {
                        mods |= MOD_SHIFT;
                    }
                    if h.win {
                        mods |= MOD_WIN;
                    }
                    mods
                };
                let mut registered: Vec<i32> = Vec::new();
                // Virtual-key codes for A-Z / 0-9 equal their ASCII.
                for (id, label, hotkey) in [(PAUSE_ID, "pause", pause), (STOP_ID, "stop", stop)] {
                    if let Some(hotkey) = hotkey {
                        let result = unsafe {
                            RegisterHotKey(
                                None,
                                id,
                                HOT_KEY_MODIFIERS(modifiers(&hotkey).0),
                                hotkey.key as u32,
                            )
                        };
                        match result {
                            Ok(()) => registered.push(id),
                            Err(e) => errors.push(format!(
                                "{label} hotkey could not be registered ({e}); \
                                 another app may already use it — recording continues \
                                 without it"
                            )),
                        }
                    }
                }
                let _ = tx.send(ControllerCmd::HotkeyStatus { errors });
                if !stop_flag.load(Ordering::SeqCst) {
                    let mut msg = MSG::default();
                    loop {
                        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                        if result.0 <= 0 || msg.message == WM_QUIT {
                            break;
                        }
                        if msg.message == WM_HOTKEY {
                            let cmd = match msg.wParam.0 as i32 {
                                PAUSE_ID => Some(ControllerCmd::TogglePause),
                                STOP_ID => Some(ControllerCmd::HotkeyStop),
                                _ => None,
                            };
                            if let Some(cmd) = cmd {
                                if tx.send(cmd).is_err() {
                                    break;
                                }
                            }
                        }
                        if stop_flag.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                }
                for id in registered {
                    let _ = unsafe { UnregisterHotKey(None, id) };
                }
                let _ = (LPARAM(0), WPARAM(0));
            })
            .expect("spawn hotkey thread");
        Some(control)
    }

    #[cfg(not(windows))]
    pub fn start_hotkeys(
        _pause_hotkey: &str,
        _stop_hotkey: &str,
        _tx: Sender<ControllerCmd>,
    ) -> Option<HotkeyControl> {
        None
    }

    #[cfg(windows)]
    pub fn stop_hotkeys(control: HotkeyControl) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        control.stop.store(true, Ordering::SeqCst);
        let thread_id = control.thread_id.load(Ordering::SeqCst);
        if thread_id != 0 {
            // If the thread has not registered yet it checks the
            // stop flag right after registering and exits then.
            let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }

    #[cfg(not(windows))]
    pub fn stop_hotkeys(_control: HotkeyControl) {}

    /// Keep the native frame out of the capture
    /// (`WDA_EXCLUDEFROMCAPTURE` via the capture crate).
    #[cfg(windows)]
    pub fn exclude_frame_from_capture(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: hwnd is the frame window owned by the frame
        // thread, alive for the whole recording.
        match unsafe {
            croploop_capture::exclude_window_from_capture(hwnd as *mut std::ffi::c_void)
        } {
            Ok(affinity) => {
                eprintln!("croploop: frame excluded from capture (affinity {affinity})")
            }
            Err(e) => eprintln!("croploop: excluding frame from capture failed: {e}"),
        }
    }

    #[cfg(not(windows))]
    pub fn exclude_frame_from_capture(_hwnd: isize) {}

    /// Single-instance check. `First(guard)` keeps the mutex handle
    /// alive for the process lifetime; `Second` means another
    /// instance was found (and asked to show its frame) and this
    /// process should exit.
    pub enum Instance {
        First(#[allow(dead_code)] Option<isize>),
        Second,
    }

    #[cfg(windows)]
    pub fn single_instance(want_settings: bool) -> Instance {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
        use windows::Win32::System::Threading::CreateMutexW;
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        let name = wide("CropLoopSingleInstance");
        // SAFETY: name is NUL-terminated and outlives the call.
        match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
            Ok(handle) => {
                // GetLastError must be read immediately: it reports
                // ERROR_ALREADY_EXISTS when the mutex pre-existed
                // even though CreateMutexW succeeded.
                if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                    let class = wide("CropLoopFrame");
                    if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) }
                    {
                        let _ = unsafe {
                            PostMessageW(
                                hwnd,
                                croploop_frame::WM_APP_SHOW,
                                WPARAM(if want_settings { 1 } else { 0 }),
                                LPARAM(0),
                            )
                        };
                    } else {
                        eprintln!(
                            "croploop: another instance is running but its frame \
                             window was not found"
                        );
                    }
                    Instance::Second
                } else {
                    Instance::First(Some(handle.0 as isize))
                }
            }
            Err(e) => {
                eprintln!("croploop: single-instance mutex failed ({e}); continuing");
                Instance::First(None)
            }
        }
    }

    #[cfg(not(windows))]
    pub fn single_instance(_want_settings: bool) -> Instance {
        Instance::First(None)
    }

    /// Put bytes on the Windows clipboard in `format`, taking
    /// ownership of the global memory block on success.
    #[cfg(windows)]
    fn set_clipboard(format: u32, bytes: &[u8]) -> Result<(), String> {
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
                .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(hglobal);
                return Err("GlobalLock failed".into());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            let _ = GlobalUnlock(hglobal);
            if let Err(e) = OpenClipboard(None) {
                let _ = GlobalFree(hglobal);
                return Err(format!("OpenClipboard failed: {e}"));
            }
            let result = (|| {
                EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;
                SetClipboardData(format, HANDLE(hglobal.0))
                    .map_err(|e| format!("SetClipboardData failed: {e}"))?;
                Ok::<(), String>(())
            })();
            let _ = CloseClipboard();
            if result.is_err() {
                // Ownership only transfers on success.
                let _ = GlobalFree(hglobal);
            }
            result
        }
    }

    /// Copy the GIF as a file (`CF_HDROP`), so pasting into
    /// Explorer / chat apps attaches the file itself.
    #[cfg(windows)]
    pub fn copy_file(path: &Path) -> Result<(), String> {
        const CF_HDROP: u32 = 15;
        // DROPFILES layout (Win32_UI_Shell is not in our feature
        // set, so spell the 20-byte header out):
        // u32 pFiles, POINT pt (2×i32), BOOL fNC, BOOL fWide.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&20u32.to_ne_bytes()); // offset of file list
        bytes.extend_from_slice(&0i32.to_ne_bytes()); // pt.x
        bytes.extend_from_slice(&0i32.to_ne_bytes()); // pt.y
        bytes.extend_from_slice(&0i32.to_ne_bytes()); // fNC
        bytes.extend_from_slice(&1i32.to_ne_bytes()); // fWide (UTF-16)
        for unit in path.to_string_lossy().encode_utf16() {
            bytes.extend_from_slice(&unit.to_ne_bytes());
        }
        bytes.extend_from_slice(&0u16.to_ne_bytes()); // end of path
        bytes.extend_from_slice(&0u16.to_ne_bytes()); // end of list
        set_clipboard(CF_HDROP, &bytes)
    }

    #[cfg(not(windows))]
    pub fn copy_file(_path: &Path) -> Result<(), String> {
        Err("copying the file is only available on Windows in this build".into())
    }

    /// Copy the GIF path as text (`CF_UNICODETEXT`).
    #[cfg(windows)]
    pub fn copy_path(path: &Path) -> Result<(), String> {
        const CF_UNICODETEXT: u32 = 13;
        let mut bytes = Vec::new();
        for unit in path.to_string_lossy().encode_utf16() {
            bytes.extend_from_slice(&unit.to_ne_bytes());
        }
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        set_clipboard(CF_UNICODETEXT, &bytes)
    }

    #[cfg(not(windows))]
    pub fn copy_path(_path: &Path) -> Result<(), String> {
        Err("copying the path is only available on Windows in this build".into())
    }

    /// Native save dialog for ask-first. Returns the chosen path
    /// (`.gif` appended when missing), or `None` on cancel.
    /// No dialog plugin/dependency: comdlg32 via the `windows`
    /// crate already used for hotkeys/clipboard.
    #[cfg(windows)]
    pub fn save_gif_dialog(
        owner_hwnd: isize,
        initial_dir: &Path,
        suggested_name: &str,
    ) -> Option<PathBuf> {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Controls::Dialogs::{
            GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
            OFN_PATHMUSTEXIST, OPENFILENAMEW,
        };

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        // Filter is double-NUL-terminated pairs.
        let filter: Vec<u16> = "GIF image\0*.gif\0All files\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title = wide("Save recording as GIF");
        let def_ext = wide("gif");
        let initial = wide(&initial_dir.to_string_lossy());
        let mut file_buf: Vec<u16> = vec![0; 4096];
        let suggested: Vec<u16> = suggested_name.encode_utf16().collect();
        let copy_len = suggested.len().min(file_buf.len() - 1);
        file_buf[..copy_len].copy_from_slice(&suggested[..copy_len]);

        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: HWND(owner_hwnd as *mut std::ffi::c_void),
            lpstrFilter: PCWSTR(filter.as_ptr()),
            nFilterIndex: 1,
            lpstrFile: PWSTR(file_buf.as_mut_ptr()),
            nMaxFile: file_buf.len() as u32,
            lpstrInitialDir: PCWSTR(initial.as_ptr()),
            lpstrTitle: PCWSTR(title.as_ptr()),
            Flags: OFN_EXPLORER
                | OFN_OVERWRITEPROMPT
                | OFN_PATHMUSTEXIST
                | OFN_HIDEREADONLY
                | OFN_NOCHANGEDIR,
            lpstrDefExt: PCWSTR(def_ext.as_ptr()),
            ..Default::default()
        };
        // SAFETY: all pointers reference live buffers above for the
        // duration of the modal call; lpstrFile is writable with
        // nMaxFile capacity as documented.
        let ok = unsafe { GetSaveFileNameW(&mut ofn) };
        if !ok.as_bool() {
            return None; // cancelled (or dialog error: treat as cancel, spool is kept)
        }
        let end = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        let chosen = String::from_utf16_lossy(&file_buf[..end]);
        if chosen.trim().is_empty() {
            return None;
        }
        let mut path = PathBuf::from(chosen);
        if path
            .extension()
            .map(|e| !e.eq_ignore_ascii_case("gif"))
            .unwrap_or(true)
        {
            path.set_extension("gif");
        }
        Some(path)
    }

    #[cfg(not(windows))]
    pub fn save_gif_dialog(
        _owner_hwnd: isize,
        initial_dir: &Path,
        suggested_name: &str,
    ) -> Option<PathBuf> {
        // No native dialog route on this platform yet (macOS/Linux
        // stages): fall back to the suggested auto-save path so
        // ask-first never blocks saving. Documented limitation.
        eprintln!("croploop: ask-first dialog unavailable on this platform; auto-saving");
        Some(initial_dir.join(suggested_name))
    }

    /// Copy arbitrary text (diagnostics) to the clipboard.
    #[cfg(windows)]
    pub fn copy_text(text: &str) -> Result<(), String> {
        const CF_UNICODETEXT: u32 = 13;
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_ne_bytes());
        }
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        set_clipboard(CF_UNICODETEXT, &bytes)
    }

    #[cfg(not(windows))]
    pub fn copy_text(_text: &str) -> Result<(), String> {
        Err("copying is only available on Windows in this build".into())
    }

    /// Human-readable OS version for diagnostics. Windows reads
    /// the registry values Settings itself shows (ProductName /
    /// DisplayVersion / CurrentBuildNumber); no network, no WMI.
    #[cfg(windows)]
    pub fn os_version() -> String {
        use windows::core::PCWSTR;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

        fn read_value(name: &str) -> Option<String> {
            fn wide(s: &str) -> Vec<u16> {
                s.encode_utf16().chain(std::iter::once(0)).collect()
            }
            let subkey = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
            let value = wide(name);
            let mut buf: Vec<u16> = vec![0; 256];
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: buffers live for the call; size is in bytes.
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(subkey.as_ptr()),
                    PCWSTR(value.as_ptr()),
                    RRF_RT_REG_SZ,
                    None,
                    Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                    Some(&mut bytes),
                )
            };
            if status.is_err() {
                return None;
            }
            let units = (bytes as usize / 2).min(buf.len());
            let text = String::from_utf16_lossy(&buf[..units]);
            let text = text.trim_end_matches('\0').trim().to_string();
            (!text.is_empty()).then_some(text)
        }

        let product = read_value("ProductName").unwrap_or_else(|| "Windows".to_string());
        let display = read_value("DisplayVersion");
        let build = read_value("CurrentBuildNumber");
        let mut out = product;
        if let Some(display) = display {
            out.push_str(&format!(" {display}"));
        }
        if let Some(build) = build {
            out.push_str(&format!(" (build {build})"));
        }
        out.push_str(&format!(", {}", std::env::consts::ARCH));
        out
    }

    #[cfg(not(windows))]
    pub fn os_version() -> String {
        format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Open the containing folder with the GIF selected.
    pub fn open_folder(gif_path: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            // Explorer exits non-zero even on success; only spawn
            // failure is an error.
            std::process::Command::new("explorer")
                .arg(format!("/select,{}", gif_path.display()))
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("opening Explorer failed: {e}"))
        }
        #[cfg(not(windows))]
        {
            let dir = gif_path.parent().unwrap_or(Path::new("."));
            #[cfg(target_os = "macos")]
            let program = "open";
            #[cfg(not(target_os = "macos"))]
            let program = "xdg-open";
            std::process::Command::new(program)
                .arg(dir)
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("opening folder failed: {e}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands (exact names/shapes the frontend is written against)
// ---------------------------------------------------------------------------

/// App version, single-sourced from the workspace Cargo.toml.
#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Full UI state for the expanded result / gear panel.
#[tauri::command]
fn get_ui_state(shared: State<'_, Shared>) -> UiStateInfo {
    ui_state(&shared.snapshot)
}

/// Frontend reports the view it is showing (user navigation), so
/// backend decisions (e.g. collapsing the panel when recording
/// starts) respect unsaved settings edits.
#[tauri::command]
fn report_view(view: String, shared: State<'_, Shared>) {
    if let Some(view) = UiView::parse(&view) {
        shared.snapshot.lock().expect("snapshot lock").current_view = view;
    }
}

/// Frontend reports its unsaved hotkey edits (or `null` when
/// they are back to the saved values), so destroying the
/// panel cannot discard them: the draft rides in the UI state
/// and a recreated panel restores it as unsaved changes. It
/// is never persisted and never applied implicitly — only the
/// gear sheet's Save hotkeys writes settings. Length-capped:
/// a hotkey string is short, and this is webview input.
#[tauri::command]
fn report_settings_draft(draft: Option<SettingsDraftInfo>, shared: State<'_, Shared>) {
    if draft
        .as_ref()
        .is_some_and(|draft| draft.pause_hotkey.len() > 64 || draft.stop_hotkey.len() > 64)
    {
        // Oversized report ignored; the last sane draft stays.
        return;
    }
    shared
        .snapshot
        .lock()
        .expect("snapshot lock")
        .settings_draft = draft;
}

/// Welcome "Get started": back to the frame, or settings when
/// there is no frame.
#[tauri::command]
fn dismiss_welcome(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::DismissWelcome);
}

#[tauri::command]
fn get_result(shared: State<'_, Shared>) -> Option<ResultInfo> {
    shared.snapshot().result
}

#[tauri::command]
fn get_encode_state(shared: State<'_, Shared>) -> EncodeStateInfo {
    let snap = shared.snapshot();
    EncodeStateInfo {
        encoding: snap.encoding,
        frames_done: snap.frames_done,
        frames_total: snap.frames_total,
        result: snap.result,
        status: snap.encode_status,
        error: snap.encode_error,
        can_retry: snap.can_retry,
    }
}

/// Start making a smaller copy (`gentle` same dimensions, or
/// `half` half dimensions; original always kept) on the encode
/// worker. Returns the *current* result immediately; the new one
/// arrives via `encode-progress` / `encode-finished` events (and
/// `get_encode_state` / `get_result`). Blocking the command thread
/// for a full encode would freeze IPC, so this is deliberately
/// fire-and-report.
#[tauri::command]
fn reexport_smaller(shared: State<'_, Shared>, mode: String) -> Result<ResultInfo, String> {
    let mode = match mode.as_str() {
        "gentle" => MakeSmallerMode::Gentle,
        "half" => MakeSmallerMode::HalfDimensions,
        _ => return Err("unknown smaller mode".into()),
    };
    let snap = shared.snapshot();
    let current = snap.result.ok_or("no result to re-export")?;
    if snap.encoding {
        return Err("encoding already in progress".into());
    }
    shared.send(ControllerCmd::ReexportSmaller(mode));
    Ok(current)
}

#[tauri::command]
fn retry_encode(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::RetryEncode);
}

#[tauri::command]
fn cancel_encode(shared: State<'_, Shared>) {
    if let Some(cancel) = shared
        .cancel_encode
        .lock()
        .expect("cancel slot lock")
        .as_ref()
    {
        cancel.store(true, Ordering::SeqCst);
    }
}

/// Delete GIF + spool, return to the frame (or settings).
#[tauri::command]
fn delete_take(shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::DeleteTake(ack_tx));
    ack_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "controller did not answer delete_take".to_string())?
}

fn current_gif_path(shared: &Shared) -> Result<PathBuf, String> {
    shared
        .snapshot()
        .result
        .map(|r| PathBuf::from(r.gif_path))
        .ok_or_else(|| "no recording yet".to_string())
}

#[tauri::command]
fn open_folder(shared: State<'_, Shared>) -> Result<(), String> {
    win::open_folder(&current_gif_path(&shared)?)
}

/// Copy the GIF file itself (CF_HDROP on Windows).
#[tauri::command]
fn copy_file(shared: State<'_, Shared>) -> Result<(), String> {
    win::copy_file(&current_gif_path(&shared)?)
}

/// Copy the GIF path as text (CF_UNICODETEXT on Windows).
#[tauri::command]
fn copy_path(shared: State<'_, Shared>) -> Result<(), String> {
    win::copy_path(&current_gif_path(&shared)?)
}

/// Discard the take's spool (GIF kept) and show the frame idle
/// for the next take.
#[tauri::command]
fn record_again(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::RecordAgain);
}

/// "Done" with this take: spool deleted (so re-export is no
/// longer possible), GIF remains in the save folder, back to the
/// frame. Merely collapsing the panel keeps the take available.
#[tauri::command]
fn close_result(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::CloseResult);
}

#[tauri::command]
fn get_settings(shared: State<'_, Shared>) -> SettingsInfo {
    shared.snapshot().settings
}

/// Persist a gear-sheet settings patch; it applies from the
/// next recording. Only gear-owned fields are accepted (see
/// `GearSettingsPatch`), and the controller merges the patch
/// into its current settings, so the toolbar's fps/quality/
/// cursor keep their current values however stale the gear
/// sheet's snapshot was. Resolves only with
/// the actual outcome, like `recover_take`: `async` + no ack
/// timeout, so a slow controller (busy behind a save dialogue,
/// say) can never commit after the frontend has already
/// reported failure. If the controller is gone the ack sender
/// is dropped with the command and this rejects instead of
/// hanging.
#[tauri::command(async)]
fn save_settings(patch: GearSettingsPatch, shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::SaveSettings(patch.into(), ack_tx));
    ack_rx
        .recv()
        .map_err(|_| "controller did not answer save_settings".to_string())?
}

#[tauri::command]
fn get_recovery(shared: State<'_, Shared>) -> Vec<RecoveryInfo> {
    shared.snapshot().recovery
}

/// Encode a recovered spool; the window switches to the result
/// view. Resolves only with the actual outcome (encode started)
/// and rejects when recovery does not start, so the frontend
/// can release its busy state. `async` + no ack timeout: the
/// ask-before-saving dialogue may stay open as long as the user
/// needs, and that wait must not freeze the window.
#[tauri::command(async)]
fn recover_take(spool_path: String, shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::RecoverTake(
        PathBuf::from(spool_path),
        ack_tx,
    ));
    ack_rx
        .recv()
        .map_err(|_| "controller did not answer recover_take".to_string())?
}

#[tauri::command]
fn discard_recovery(spool_path: String, shared: State<'_, Shared>) {
    shared.send(ControllerCmd::DiscardRecovery(PathBuf::from(spool_path)));
}

/// Plain-text diagnostics the user can paste into a bug report.
/// Assembled locally from the snapshot; nothing is sent anywhere.
/// Save-folder paths are included because "where did it save" is
/// a common report — the UI tells the user to review before
/// sharing.
fn diagnostics_text(shared: &Shared) -> String {
    let snap = shared.snapshot();
    let settings = &snap.settings;
    let mut out = String::new();
    out.push_str("CropLoop diagnostics\n");
    out.push_str(&format!("version: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("os: {}\n", win::os_version()));
    out.push_str(&format!("capture backend: {}\n", snap.backend_name));
    out.push_str(&format!("capture source: {}\n", snap.source_summary));
    out.push_str(&format!("capture border: {}\n", snap.border_status));
    out.push_str(&format!(
        "settings: fps={}, quality={}, cursor={}, click_highlights={}, ask_first={}, pause_hotkey={}, stop_hotkey={}\n",
        settings.fps,
        settings.quality,
        settings.cursor_enabled,
        settings.click_highlights,
        settings.ask_first,
        settings.pause_hotkey,
        settings.stop_hotkey,
    ));
    out.push_str(&format!(
        "capture mode: {}, delayed start: {} s, region: {}x{}\n",
        snap.capture_mode, snap.delay_secs, snap.region_width, snap.region_height
    ));
    out.push_str(&format!(
        "save folder: {}\n",
        settings
            .save_dir
            .clone()
            .unwrap_or_else(|| format!("default ({})", default_save_dir().display()))
    ));
    out.push_str(&format!(
        "state: phase={}, encode_status={:?}, encoding={}, has_result={}, recoverable_spools={}\n",
        snap.phase,
        snap.encode_status,
        snap.encoding,
        snap.result.is_some(),
        snap.recovery.len()
    ));
    if let Some(error) = &snap.encode_error {
        out.push_str(&format!("encode error: {error}\n"));
    }
    if let Some(result) = &snap.result {
        out.push_str(&format!(
            "last result: {}x{}, {} ms, {} frames, {} dropped, {} bytes, {}\n",
            result.width,
            result.height,
            result.duration_ms,
            result.frames,
            result.dropped_frames,
            result.size_bytes,
            result.quality
        ));
    }
    if let Some(error) = &snap.hotkey_error {
        out.push_str(&format!("hotkey problem: {error}\n"));
    }
    if snap.recent_errors.is_empty() {
        out.push_str("recent errors: none\n");
    } else {
        out.push_str("recent errors (oldest first):\n");
        for error in &snap.recent_errors {
            out.push_str(&format!("  - {error}\n"));
        }
    }
    out.push_str("telemetry: none (local-only app)\n");
    out
}

#[tauri::command]
fn get_diagnostics(shared: State<'_, Shared>) -> String {
    diagnostics_text(&shared)
}

#[tauri::command]
fn copy_diagnostics(shared: State<'_, Shared>) -> Result<(), String> {
    win::copy_text(&diagnostics_text(&shared))
}

#[tauri::command]
fn mark_onboarding_seen(shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::MarkOnboardingSeen(ack_tx));
    ack_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "controller did not answer mark_onboarding_seen".to_string())?
}

/// Persist the welcome "don't show again" choice (either way, so
/// Settings can re-enable the welcome).
#[tauri::command]
fn set_onboarding_seen(seen: bool, shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::SetOnboardingSeen(seen, ack_tx));
    ack_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "controller did not answer set_onboarding_seen".to_string())?
}

#[tauri::command]
fn open_settings(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::OpenSettings);
}

/// Webview transport (result-card keyboard). Record starts on
/// the confirmed region and returns to the toolbar;
/// pause/resume/stop/cancel mirror the toolbar and hotkeys.
#[tauri::command]
fn record_start(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::Transport(TransportAction::Record));
}

#[tauri::command]
fn record_pause(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::Transport(TransportAction::Pause));
}

#[tauri::command]
fn record_resume(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::Transport(TransportAction::Resume));
}

#[tauri::command]
fn record_stop(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::Transport(TransportAction::Stop));
}

#[tauri::command]
fn record_cancel(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::Transport(TransportAction::Cancel));
}

/// Resolution preset: resize the frame region. The
/// size actually applied (after work-area clamping) returns in
/// the snapshot via the frame's `RegionChanged`. `async` so the
/// up-to-10s controller ack wait runs off the main thread
/// instead of freezing the window.
#[tauri::command(async)]
fn set_region_preset(width: u32, height: u32, shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::SetRegionSize {
        width,
        height,
        ack: ack_tx,
    });
    ack_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "controller did not answer set_region_preset".to_string())?
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn settings_requested() -> bool {
    std::env::args().any(|a| a == "--settings") || std::env::var_os("CROPLOOP_SETTINGS").is_some()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Single instance (Windows): a second launch shows the running
    // instance's frame and exits. The guard keeps the mutex alive
    // for the whole process.
    let _instance_guard = match win::single_instance(settings_requested()) {
        win::Instance::First(guard) => guard,
        win::Instance::Second => return,
    };

    let settings = settings_path()
        .map(|path| Settings::load(&path))
        .unwrap_or_default();
    let shell = shell_state_path()
        .map(|path| ShellState::load(&path))
        .unwrap_or_default();
    let want_frame = cfg!(windows) && !settings_requested();
    // Spool cache dir: the session crate's default, so recovery
    // scans exactly where recordings spool.
    let spool_dir = SessionConfig::default().spool_dir;

    let (cmd_tx, cmd_rx) = mpsc::channel::<ControllerCmd>();
    let snapshot = Arc::new(Mutex::new(Snapshot::new(&settings)));
    let quitting = Arc::new(AtomicBool::new(false));
    let cancel_slot = Arc::new(Mutex::new(None));
    let frame_alive = Arc::new(AtomicBool::new(false));
    let shared = Shared {
        snapshot: snapshot.clone(),
        cmd_tx: cmd_tx.clone(),
        quitting: quitting.clone(),
        cancel_encode: cancel_slot.clone(),
    };

    let app = tauri::Builder::default()
        .manage(shared)
        .invoke_handler(tauri::generate_handler![
            app_version,
            get_ui_state,
            report_view,
            report_settings_draft,
            dismiss_welcome,
            get_result,
            get_encode_state,
            reexport_smaller,
            retry_encode,
            cancel_encode,
            delete_take,
            open_folder,
            copy_file,
            copy_path,
            record_again,
            close_result,
            get_settings,
            save_settings,
            get_recovery,
            recover_take,
            discard_recovery,
            get_diagnostics,
            copy_diagnostics,
            mark_onboarding_seen,
            set_onboarding_seen,
            open_settings,
            record_start,
            record_pause,
            record_resume,
            record_stop,
            record_cancel,
            set_region_preset,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    // The controller decides: keep for encoding,
                    // destroy the webview (frame keeps running,
                    // take retained), or quit when no frame is
                    // left. It destroys the window itself.
                    api.prevent_close();
                    window
                        .state::<Shared>()
                        .send(ControllerCmd::CloseMainWindow);
                }
            }
        })
        .setup(move |app| {
            let controller = Controller {
                app: app.handle().clone(),
                rx: cmd_rx,
                tx: cmd_tx,
                snapshot,
                quitting,
                cancel_slot,
                settings,
                session: None,
                phase: Phase::Idle,
                encoding: false,
                frame: None,
                frame_hwnd: 0,
                toolbar_hwnd: 0,
                overlay_hwnd: 0,
                frame_closing: false,
                region_confirmed: shell.region.is_some(),
                shell,
                shell_dirty: false,
                last_shell_write: Instant::now(),
                welcome_dismissed: false,
                welcome_visible: false,
                toast_visible: false,
                toast_generation: 0,
                recovery_pending_toast: false,
                frame_alive: false,
                frame_alive_flag: frame_alive,
                want_frame,
                hotkeys: None,
                click_poller: croploop_capture::ClickPoller::new(),
                quit_after_result_close: false,
                last_spool: None,
                last_result: None,
                spool_dir,
                pending_pump_error: None,
                last_region: None,
                pending_region_size: None,
                last_elapsed_publish: Instant::now(),
                last_toolbar_push: Instant::now(),
            };
            // Startup is rectangle + toolbar with no webview
            // (gear panel only for --settings / no frame); the
            // controller decides after its recovery scan.
            std::thread::Builder::new()
                .name("croploop-controller".into())
                .spawn(move || controller.run())
                .expect("spawn controller thread");
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building CropLoop");

    app.run(|app_handle, event| {
        if let RunEvent::ExitRequested { api, .. } = event {
            // No webview is the normal state (rectangle +
            // toolbar only); only an explicit quit may exit.
            if !app_handle.state::<Shared>().quitting.load(Ordering::SeqCst) {
                api.prevent_exit();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_only_for_cancelled_or_failed_with_spool_and_no_result() {
        // The beta.1 dead-end: a cancelled encode must be
        // retryable from snapshot state alone.
        assert!(derive_can_retry(EncodeStatus::Cancelled, true, false));
        assert!(derive_can_retry(EncodeStatus::Failed, true, false));
        assert!(!derive_can_retry(EncodeStatus::Cancelled, false, false));
        assert!(!derive_can_retry(EncodeStatus::Failed, true, true));
        assert!(!derive_can_retry(EncodeStatus::Ready, true, false));
        assert!(!derive_can_retry(EncodeStatus::Encoding, true, false));
        assert!(!derive_can_retry(EncodeStatus::Idle, true, false));
    }

    #[test]
    fn queued_record_cannot_discard_unsaved_take() {
        // Spool-only take (cancelled/failed encode, cancelled
        // save dialogue on Stop/Retry/recovery): a Record intent
        // queued behind the dialogue must be rejected when it is
        // processed after cancellation.
        assert!(record_would_discard_unsaved_take(true, false));
        // Finished GIF: Record may supersede it (spool only goes).
        assert!(!record_would_discard_unsaved_take(true, true));
        // Nothing recorded / spool already gone: Record is free.
        assert!(!record_would_discard_unsaved_take(false, false));
        assert!(!record_would_discard_unsaved_take(false, true));
    }

    #[test]
    fn recovering_second_spool_cannot_discard_unsaved_take() {
        // Unsaved take (spool only, no GIF) + a different
        // recovery target: recovery replaces the shown take and
        // would delete/orphan the unsaved spool, so reject.
        assert!(recovery_would_discard_unsaved_take(true, false, false));
        // Recovering the unsaved take's own spool is its retry
        // path and stays allowed.
        assert!(!recovery_would_discard_unsaved_take(true, false, true));
        // Finished GIF may be superseded (spool only goes).
        assert!(!recovery_would_discard_unsaved_take(true, true, false));
        // Nothing unsaved: recovery is free.
        assert!(!recovery_would_discard_unsaved_take(false, false, false));
        assert!(!recovery_would_discard_unsaved_take(false, true, false));
    }

    #[test]
    fn startup_goes_straight_to_rectangle_and_toolbar() {
        // With a frame: no startup webview at all, first run or
        // recovery pending (welcome is the toolbar prompt,
        // recovery is announced by toast and waits in the gear
        // sheet).
        assert_eq!(startup_view(true), None);
        // --settings / no frame: gear panel.
        assert_eq!(startup_view(false), Some(UiView::Settings));
    }

    /// Panel-placement geometry at a 44 px row height.
    fn toolbar_geometry(
        panel_width: i32,
        current_width: i32,
        strip_height: i32,
    ) -> ToolbarGeometry {
        ToolbarGeometry {
            panel_width,
            current_width,
            row_height: 44,
            strip_height,
        }
    }

    #[test]
    fn panel_expands_upward_from_toolbar_at_same_width() {
        // Toolbar row near the bottom of a 1920x1040 work area:
        // panel sits directly above it, same width, left edges
        // aligned, bottom edge a small gap above the row.
        let work = Region::new(0, 0, 1920, 1040);
        let placed = panel_placement((560, 980), toolbar_geometry(770, 770, 0), work, 540, 6);
        assert_eq!(placed.width, 770);
        assert_eq!(placed.x, 560);
        assert!(placed.grows_up);
        assert_eq!(placed.height, 540);
        assert_eq!(placed.y + placed.height, 980 - 6);
    }

    #[test]
    fn panel_grows_downward_near_top_edge() {
        let work = Region::new(0, 0, 1920, 1040);
        let placed = panel_placement((560, 12), toolbar_geometry(770, 770, 0), work, 540, 6);
        assert!(!placed.grows_up);
        assert_eq!(placed.y, 12 + 44 + 6);
        assert_eq!(placed.height, 540);
        assert!(placed.y + placed.height <= 1040);
    }

    #[test]
    fn predicted_final_size_range_brackets_point_estimate() {
        assert_eq!(predicted_final_size_range(Quality::Balanced, 0), (0, 0));
        let (low, high) = predicted_final_size_range(Quality::Balanced, 10_000_000);
        assert!(low < 3_500_000 && high > 3_500_000, "{low}..{high}");
        let (small_low, _) = predicted_final_size_range(Quality::Small, 10_000_000);
        let (_, sharp_high) = predicted_final_size_range(Quality::Sharp, 10_000_000);
        assert!(small_low < sharp_high);
    }

    #[test]
    fn panel_height_clamps_to_space_and_never_covers_toolbar() {
        // Small work area, toolbar mid-screen: neither side
        // holds the full height, so the panel takes the larger
        // side and still leaves the row uncovered.
        let work = Region::new(0, 0, 1280, 700);
        let placed = panel_placement((200, 330), toolbar_geometry(770, 770, 0), work, 540, 6);
        assert!(placed.height < 540);
        assert!(placed.y >= work.y);
        assert!(placed.y + placed.height <= 330 - 6);
    }

    #[test]
    fn panel_x_clamps_into_work_area_with_toolbar() {
        // A row dragged past the right edge is clamped by the
        // frame; the panel's left edge follows the displayed
        // row, not the intended one.
        let work = Region::new(0, 0, 1920, 1040);
        let placed = panel_placement((1800, 980), toolbar_geometry(770, 770, 0), work, 540, 6);
        assert_eq!(placed.x, 1920 - 770);
        assert_eq!(placed.x + placed.width, 1920);
    }

    #[test]
    fn panel_attaches_above_welcome_toast_strip() {
        // A strip above the row is part of the toolbar window:
        // growing up, the panel's bottom edge clears the strip
        // top, not just the row, so it never covers the strip.
        let work = Region::new(0, 0, 1920, 1040);
        let strip = 66; // welcome strip at 96 DPI
        let placed = panel_placement((560, 980), toolbar_geometry(770, 770, strip), work, 540, 6);
        assert!(placed.grows_up);
        assert_eq!(placed.y + placed.height, 980 - strip - 6);
        // Toast + welcome together stack above the row.
        let both = panel_placement(
            (560, 980),
            toolbar_geometry(770, 770, 38 + 66),
            work,
            540,
            6,
        );
        assert_eq!(both.y + both.height, 980 - 104 - 6);
    }

    #[test]
    fn panel_accounts_for_strip_displacement_at_top_edge() {
        // Intended row near the top with a strip showing: the
        // whole toolbar window clamps into the work area, so
        // the displayed row is displaced down by the strip
        // overflow. Growing down, the panel must start below
        // the displayed row bottom, not the intended one.
        let work = Region::new(0, 0, 1920, 1040);
        assert_eq!(
            displayed_toolbar_geometry((560, 30), toolbar_geometry(770, 770, 66), work),
            (560, 0, 110)
        );
        let placed = panel_placement((560, 30), toolbar_geometry(770, 770, 66), work, 540, 6);
        assert!(!placed.grows_up);
        assert_eq!(placed.y, 110 + 6);
        // Without the strip the same intended row places the
        // panel directly below it.
        let bare = panel_placement((560, 30), toolbar_geometry(770, 770, 0), work, 540, 6);
        assert_eq!(bare.y, 30 + 44 + 6);
    }

    #[test]
    fn panel_anchor_uses_current_morph_width_and_stable_panel_width() {
        // Narrower morph (e.g. encoding) near the right edge:
        // the displayed row clamps at its current width, so it
        // sits further right than the full idle row would. The
        // panel keeps its stable full width and shifts left
        // only as far as that width needs to stay in the work
        // area, anchored from the displayed row.
        let work = Region::new(0, 0, 1920, 1040);
        assert_eq!(
            displayed_toolbar_geometry((1500, 980), toolbar_geometry(770, 400, 0), work).0,
            1500
        );
        assert_eq!(
            displayed_toolbar_geometry((1500, 980), toolbar_geometry(770, 770, 0), work).0,
            1920 - 770
        );
        let placed = panel_placement((1500, 980), toolbar_geometry(770, 400, 0), work, 540, 6);
        assert_eq!(placed.width, 770);
        assert_eq!(placed.x, 1920 - 770);
        assert_eq!(placed.x + placed.width, 1920);
        // Away from the edge the narrower row and the stable
        // panel share the left-edge anchor exactly.
        let roomy = panel_placement((560, 980), toolbar_geometry(770, 400, 0), work, 540, 6);
        assert_eq!(roomy.x, 560);
        assert_eq!(roomy.width, 770);
    }

    #[test]
    fn panel_fallback_is_centred_and_clamped() {
        let work = Region::new(100, 50, 1000, 800);
        let placed = panel_fallback_placement(work, 1.5, PANEL_HEIGHT_LOGICAL);
        assert!(!placed.anchored);
        assert_eq!(placed.width, 1000);
        assert_eq!(placed.height, 800);
        assert_eq!((placed.x, placed.y), (100, 50));
        let roomy =
            panel_fallback_placement(Region::new(0, 0, 3840, 2080), 2.0, PANEL_HEIGHT_LOGICAL);
        assert_eq!(roomy.width, 1440);
        assert_eq!(roomy.height, 1080);
        assert_eq!(roomy.x, (3840 - 1440) / 2);
    }

    #[test]
    fn shell_state_sidecar_round_trips_and_tolerates_damage() {
        let shell = ShellState {
            region: Some(Region::new(-1920, 40, 1280, 720)),
            toolbar_position: Some((300, 900)),
            mode: CaptureMode::Window,
            delay_secs: 5,
        };
        assert_eq!(ShellState::from_json(&shell.to_json()), shell);
        // Missing/corrupt/mistyped fields fall back field by
        // field; an implausible region is dropped to drag-select
        // and an unsupported delay normalises to off.
        assert_eq!(ShellState::from_json("not json"), ShellState::default());
        assert_eq!(ShellState::from_json("{}"), ShellState::default());
        let damaged = ShellState::from_json(
            r#"{"region":{"x":0,"y":0,"width":10,"height":10},
                "toolbarPosition":{"x":"left","y":3},
                "mode":"sideways","delaySecs":7}"#,
        );
        assert_eq!(damaged, ShellState::default());
        // Unknown future fields are ignored (backward/forward
        // compatible sidecar).
        let future = ShellState::from_json(
            r#"{"version":2,"mode":"fullScreen","delaySecs":3,"extra":[1,2]}"#,
        );
        assert_eq!(future.mode, CaptureMode::FullScreen);
        assert_eq!(future.delay_secs, 3);
        assert_eq!(future.region, None);
    }

    #[test]
    fn toolbar_settings_seed_from_persisted_values() {
        let settings = Settings {
            fps: 20,
            quality: Quality::Sharp,
            cursor_enabled: false,
            ..Settings::default()
        };
        let shell = ShellState {
            region: Some(Region::new(0, 0, 800, 450)),
            toolbar_position: None,
            mode: CaptureMode::FullScreen,
            delay_secs: 3,
        };
        let seeded = toolbar_settings(&settings, &shell);
        assert_eq!(seeded.mode, CaptureMode::FullScreen);
        assert_eq!(seeded.fps, 20);
        assert_eq!(seeded.quality, QualityChoice::Sharp);
        assert!(!seeded.cursor);
        assert_eq!(seeded.delay_secs, 3);
        // No restored region: mode label must not claim window /
        // full-screen over the drag-select overlay.
        let no_region = ShellState {
            region: None,
            ..shell
        };
        assert_eq!(
            toolbar_settings(&settings, &no_region).mode,
            CaptureMode::Region
        );
        // Quality mapping round-trips for quick-setting saves.
        for quality in [Quality::Small, Quality::Balanced, Quality::Sharp] {
            assert_eq!(quality_from_choice(quality_choice(quality)), quality);
        }
    }

    #[test]
    fn encode_progress_fraction_for_toolbar() {
        assert_eq!(encode_progress_fraction(0, 0), None);
        assert_eq!(encode_progress_fraction(5, 0), None);
        assert_eq!(encode_progress_fraction(0, 10), Some(0.0));
        assert_eq!(encode_progress_fraction(5, 10), Some(0.5));
        assert_eq!(encode_progress_fraction(15, 10), Some(1.0));
    }

    #[test]
    fn closing_webview_never_strands_or_loses_a_take() {
        // Encoding with a live toolbar: progress/cancel are on
        // the toolbar, so the panel collapses like any other.
        assert_eq!(close_action(true, true, false), CloseAction::DestroyWindow);
        // Encoding with no frame: panel is the only surface.
        assert_eq!(
            close_action(true, false, true),
            CloseAction::KeepForEncoding
        );
        // Frame alive: destroy webview only, app + take retained.
        assert_eq!(close_action(false, true, false), CloseAction::DestroyWindow);
        // No frame, or frame already closed: quit, never linger.
        assert_eq!(close_action(false, false, false), CloseAction::Quit);
        assert_eq!(close_action(false, true, true), CloseAction::Quit);
    }

    #[test]
    fn view_names_round_trip_for_frontend_report() {
        for (text, view) in [
            ("welcome", UiView::Welcome),
            ("settings", UiView::Settings),
            ("help", UiView::Help),
            ("diagnostics", UiView::Diagnostics),
            ("result", UiView::Result),
            ("recovery", UiView::Recovery),
        ] {
            assert_eq!(UiView::parse(text), Some(view));
            assert_eq!(serde_json::to_string(&view).unwrap(), format!("\"{text}\""));
        }
        assert_eq!(UiView::parse("result-window"), None);
    }

    #[test]
    fn region_preset_sizes_are_validated() {
        assert!(validate_region_size(800, 450).is_ok());
        assert!(validate_region_size(1920, 1080).is_ok());
        assert!(validate_region_size(159, 450).is_err());
        assert!(validate_region_size(800, 89).is_err());
        assert!(validate_region_size(0, 0).is_err());
        assert!(validate_region_size(99_999, 450).is_err());
    }

    #[test]
    fn toolbar_state_matches_phase_so_close_mid_take_keeps_controls() {
        // Closing the webview while recording/paused must not
        // drop the toolbar to Idle (resize unlock, no
        // pause/stop); encoding keeps its progress morph (the
        // answer to non-optimistic Stop/Cancel); result/idle
        // show the idle toolbar.
        assert_eq!(
            toolbar_state_for_phase(Phase::Recording),
            ToolbarState::Recording
        );
        assert_eq!(toolbar_state_for_phase(Phase::Paused), ToolbarState::Paused);
        assert_eq!(toolbar_state_for_phase(Phase::Idle), ToolbarState::Idle);
        assert_eq!(
            toolbar_state_for_phase(Phase::Encoding),
            ToolbarState::Encoding
        );
        assert_eq!(toolbar_state_for_phase(Phase::Result), ToolbarState::Idle);
    }

    #[test]
    fn pending_region_preset_expires_instead_of_blocking_record_forever() {
        let asked = Instant::now();
        assert!(!pending_region_expired(asked, asked));
        assert!(!pending_region_expired(
            asked,
            asked + PENDING_REGION_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(pending_region_expired(
            asked,
            asked + PENDING_REGION_TIMEOUT
        ));
    }

    #[test]
    fn encode_status_serialises_for_frontend() {
        assert_eq!(
            serde_json::to_string(&EncodeStatus::Cancelled).unwrap(),
            "\"cancelled\""
        );
        assert_eq!(
            serde_json::to_string(&EncodeStatus::Ready).unwrap(),
            "\"ready\""
        );
    }

    #[test]
    fn settings_patch_merges_only_carried_fields() {
        // Gear sheet opened at 10 fps, toolbar then chose 20 fps /
        // Sharp / cursor off: a saving-options patch merged into
        // the controller's current settings must keep the newer
        // toolbar choices, not revert them from a stale base.
        let current = Settings {
            fps: 20,
            quality: Quality::Sharp,
            cursor_enabled: false,
            save_dir: Some(PathBuf::from("/tmp/old")),
            ..Settings::default()
        };
        let mut info = SettingsInfo::from(&current);
        let patch: SettingsPatch = serde_json::from_str(r#"{"askFirst":true}"#).unwrap();
        patch.apply_to(&mut info);
        assert_eq!(info.fps, 20);
        assert_eq!(info.quality, "Sharp");
        assert!(!info.cursor_enabled);
        assert!(info.ask_first);
        // Absent saveDir keeps the current folder…
        assert_eq!(info.save_dir.as_deref(), Some("/tmp/old"));
        // …while an explicit null clears it to the default.
        let patch: SettingsPatch = serde_json::from_str(r#"{"saveDir":null}"#).unwrap();
        patch.apply_to(&mut info);
        assert_eq!(info.save_dir, None);
        // And a toolbar patch likewise leaves gear fields alone.
        let patch: SettingsPatch =
            serde_json::from_str(r#"{"fps":10,"quality":"Small","cursorEnabled":true}"#).unwrap();
        patch.apply_to(&mut info);
        assert_eq!(info.fps, 10);
        assert_eq!(info.quality, "Small");
        assert!(info.cursor_enabled);
        assert!(info.ask_first);
        assert_eq!(info.save_dir, None);
    }

    #[test]
    fn gear_settings_patch_cannot_carry_toolbar_fields() {
        // The gear panel's patch type owns only save folder,
        // ask-first and hotkeys: a hotkey save merged into
        // current settings keeps newer toolbar choices, and a
        // patch trying to carry fps/quality/cursor (a stale
        // whole-record save) does not deserialise at all.
        let current = Settings {
            fps: 20,
            quality: Quality::Sharp,
            cursor_enabled: false,
            ..Settings::default()
        };
        let mut info = SettingsInfo::from(&current);
        let patch: GearSettingsPatch = serde_json::from_str(
            r#"{"pauseHotkey":"Ctrl+Shift+P","stopHotkey":"Ctrl+Shift+S","clickHighlights":false}"#,
        )
        .unwrap();
        SettingsPatch::from(patch).apply_to(&mut info);
        assert_eq!(info.pause_hotkey, "Ctrl+Shift+P");
        assert_eq!(info.stop_hotkey, "Ctrl+Shift+S");
        // Click highlights are gear-owned and default on.
        assert!(!info.click_highlights);
        assert_eq!(info.fps, 20);
        assert_eq!(info.quality, "Sharp");
        assert!(!info.cursor_enabled);
        for stale in [
            r#"{"fps":10}"#,
            r#"{"quality":"Balanced"}"#,
            r#"{"cursorEnabled":true}"#,
            r#"{"askFirst":true,"fps":10}"#,
        ] {
            assert!(
                serde_json::from_str::<GearSettingsPatch>(stale).is_err(),
                "gear patch must reject {stale}"
            );
        }
    }

    #[test]
    fn begin_encoding_panel_keeps_gear_and_no_toolbar_progress() {
        // Live toolbar: result/welcome panel is destroyed
        // (toolbar-only progress), nothing opens when closed.
        assert_eq!(
            begin_encoding_panel(true, true, UiView::Result),
            BeginEncodingPanel::Destroy
        );
        assert_eq!(
            begin_encoding_panel(true, true, UiView::Welcome),
            BeginEncodingPanel::Destroy
        );
        assert_eq!(
            begin_encoding_panel(true, false, UiView::Result),
            BeginEncodingPanel::Keep
        );
        // Gear panel is kept either way, so unsaved settings
        // edits are not discarded by an encode starting.
        for view in [
            UiView::Settings,
            UiView::Help,
            UiView::Diagnostics,
            UiView::Recovery,
        ] {
            assert_eq!(
                begin_encoding_panel(true, true, view),
                BeginEncodingPanel::Keep,
                "live toolbar, {view:?}"
            );
            assert_eq!(
                begin_encoding_panel(false, true, view),
                BeginEncodingPanel::Keep,
                "no toolbar, {view:?}"
            );
        }
        // No live toolbar: the panel is the only progress /
        // Cancel surface, so result/welcome (or no panel) goes
        // to the result view carrying it.
        assert_eq!(
            begin_encoding_panel(false, true, UiView::Result),
            BeginEncodingPanel::ShowResult
        );
        assert_eq!(
            begin_encoding_panel(false, true, UiView::Welcome),
            BeginEncodingPanel::ShowResult
        );
        assert_eq!(
            begin_encoding_panel(false, false, UiView::Settings),
            BeginEncodingPanel::ShowResult
        );
        // Toolbar availability is a live, non-closing frame.
        assert!(toolbar_available(true, false));
        assert!(!toolbar_available(true, true));
        assert!(!toolbar_available(false, false));
    }

    fn result_info(gif_path: &str, spool_path: &str, size_bytes: u64) -> ResultInfo {
        ResultInfo {
            gif_path: gif_path.to_string(),
            spool_path: spool_path.to_string(),
            width: 1280,
            height: 720,
            source_width: 1280,
            source_height: 720,
            duration_ms: 7_200,
            dropped_frames: 0,
            frames: 72,
            size_bytes,
            quality: "Balanced".to_string(),
            smaller_mode: None,
        }
    }

    #[test]
    fn smaller_copy_outcome_records_producing_mode() {
        let baseline = result_info("take.gif", "take.clsp", 2_000_000);
        let pending = SmallerCopyInfo {
            seq: 1,
            mode: SmallerModeInfo::Gentle,
            status: SmallerCopyStatus::Pending,
            baseline: SmallerCopyBaseline::from(&baseline),
        };
        // Adopted gentle copy: outcome smaller, producing mode
        // recorded so gentle is not offered again on it.
        let copy = result_info("take-smaller.gif", "take.clsp", 1_400_000);
        assert_eq!(
            settled_smaller_mode(&pending, None, &copy),
            Some((SmallerCopyStatus::Smaller, Some(SmallerModeInfo::Gentle)))
        );
        // No shrink: current GIF stands, with its own producing
        // mode preserved (a gentle copy whose half attempt did
        // not shrink keeps gentle unoffered).
        let half_pending = SmallerCopyInfo {
            mode: SmallerModeInfo::Half,
            ..pending.clone()
        };
        assert_eq!(
            settled_smaller_mode(&half_pending, Some(SmallerModeInfo::Gentle), &baseline),
            Some((SmallerCopyStatus::NotSmaller, Some(SmallerModeInfo::Gentle)))
        );
        // Larger (defensive; the session discards such copies):
        // exhausted outcome, producing mode unchanged.
        let larger = result_info("take-smaller.gif", "take.clsp", 2_100_000);
        assert_eq!(
            settled_smaller_mode(&pending, None, &larger),
            Some((SmallerCopyStatus::Larger, None))
        );
        // A different take never settles this copy.
        let other = result_info("other.gif", "other.clsp", 1_000_000);
        assert_eq!(settled_smaller_mode(&pending, None, &other), None);
        // Frontend names.
        assert_eq!(
            serde_json::to_string(&SmallerModeInfo::Gentle).unwrap(),
            "\"gentle\""
        );
        assert_eq!(
            serde_json::to_string(&SmallerModeInfo::Half).unwrap(),
            "\"half\""
        );
        assert_eq!(
            serde_json::to_string(&SmallerCopyStatus::NotSmaller).unwrap(),
            "\"notSmaller\""
        );
    }

    #[test]
    fn settings_draft_matches_only_saved_hotkeys() {
        let draft = SettingsDraftInfo {
            pause_hotkey: " Ctrl+Shift+P ".to_string(),
            stop_hotkey: "Ctrl+Shift+S".to_string(),
        };
        assert!(draft.matches_saved("Ctrl+Shift+P", "Ctrl+Shift+S"));
        assert!(!draft.matches_saved("Ctrl+Alt+Shift+P", "Ctrl+Shift+S"));
        assert!(!draft.matches_saved("Ctrl+Shift+P", "Ctrl+Alt+Shift+S"));
    }

    #[test]
    fn ui_state_carries_toolbar_copy_and_draft_for_panel_restore() {
        let snapshot = Arc::new(Mutex::new(Snapshot::new(&Settings::default())));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.toolbar_available = false;
            let mut result = result_info("take-smaller.gif", "take.clsp", 1_400_000);
            result.smaller_mode = Some(SmallerModeInfo::Gentle);
            snap.result = Some(result);
            snap.smaller_copy = Some(SmallerCopyInfo {
                seq: 3,
                mode: SmallerModeInfo::Gentle,
                status: SmallerCopyStatus::Smaller,
                baseline: SmallerCopyBaseline::from(&result_info(
                    "take.gif",
                    "take.clsp",
                    2_000_000,
                )),
            });
            snap.settings_draft = Some(SettingsDraftInfo {
                pause_hotkey: "Ctrl+Shift+P".to_string(),
                stop_hotkey: "Ctrl+Shift+S".to_string(),
            });
        }
        let json = serde_json::to_value(ui_state(&snapshot)).unwrap();
        assert_eq!(json["toolbarAvailable"], false);
        assert_eq!(json["result"]["smallerMode"], "gentle");
        assert_eq!(json["smallerCopy"]["seq"], 3);
        assert_eq!(json["smallerCopy"]["mode"], "gentle");
        assert_eq!(json["smallerCopy"]["status"], "smaller");
        assert_eq!(json["smallerCopy"]["baseline"]["sizeBytes"], 2_000_000);
        assert_eq!(json["settingsDraft"]["pauseHotkey"], "Ctrl+Shift+P");
        assert_eq!(json["settingsDraft"]["stopHotkey"], "Ctrl+Shift+S");
    }

    #[test]
    fn closing_webview_preserves_frame_countdown() {
        // Countdown lives only in the frame while the controller
        // is Idle/Result: the show-only path must push nothing
        // there (Idle would clear the countdown and kill its
        // timer), while mid-take phases still push their morph.
        assert_eq!(show_only_toolbar_state(Phase::Idle), None);
        assert_eq!(show_only_toolbar_state(Phase::Result), None);
        assert_eq!(
            show_only_toolbar_state(Phase::Recording),
            Some(ToolbarState::Recording)
        );
        assert_eq!(
            show_only_toolbar_state(Phase::Paused),
            Some(ToolbarState::Paused)
        );
        assert_eq!(
            show_only_toolbar_state(Phase::Encoding),
            Some(ToolbarState::Encoding)
        );
    }
}
