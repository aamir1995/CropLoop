//! CropLoop app shell (M4 record flow wiring, single-window UI).
//!
//! Architecture: Tauri is used only for one lazy main window
//! (label `main`) hosting welcome (a dialog) / settings / help /
//! diagnostics / result / recovery views above a media-player-style
//! control bar (transport, elapsed clock, quick settings, resolution
//! preset); the capture frame is native-drawn and
//! no webview exists in the idle/frame path (plan §4). On Windows
//! the app starts with **no Tauri window at all**
//! (`app.windows: []` in tauri.conf.json) unless the first-run
//! welcome or a recovery offer needs showing, and
//! `RunEvent::ExitRequested` is prevented while the frame is
//! alive, so closing/destroying the webview never kills the
//! recorder. The window is created on demand (welcome, settings,
//! stop/result, recovery) and destroyed on close, never hidden.
//!
//! UI state lives in the shared snapshot (see `UiStateInfo`): the
//! frontend renders from a full state fetch on load plus
//! `ui-state-changed` payloads, so a terminal encode state
//! (ready / cancelled / failed) can never be lost because an
//! event fired before a fresh webview registered its listeners —
//! the root cause of the beta.1 "loading… + Record again" window.
//! All window creation/destruction is queued on the main thread
//! in controller order, so a destroy can never land after a
//! later show and remove the window the show meant to present.
//!
//! Threads:
//! - **Main (Tauri)** — event loop; creates the single `main`
//!   window lazily and applies queued show/destroy operations.
//! - **Frame thread** (Windows) — owns the `!Send` native
//!   `FrameWindow`, forwards `FrameEvent` intents to the controller,
//!   runs the Win32 message loop. Driven back via the `Send`
//!   `FrameHandle` (PostMessageW).
//! - **Controller thread** — owns `Settings`, the
//!   `RecordSession<WgcBackend>` while a take exists, the frame
//!   handle and hotkey registration. While recording/paused it loops
//!   on `recv_timeout(16ms)` and calls `session.pump(16ms)`; frame
//!   intents, hotkeys, session events and Tauri commands all arrive
//!   on its one channel, so session state is never touched from two
//!   threads.
//! - **Encode worker** — on Stop the session is moved into a worker
//!   thread for the blocking encode (progress + cancel via
//!   `Arc<AtomicBool>`), then handed back to the controller.
//! - **Hotkey thread** (Windows, recording only) — `RegisterHotKey`
//!   for the configured pause/stop hotkeys; unregistered on
//!   stop/cancel so the keys are free the rest of the time.
//!
//! Single instance (Windows): a named mutex; a second process posts
//! `croploop_frame::WM_APP_SHOW` to the `CropLoopFrame` window and
//! exits, which also covers "relaunch while recording" (the frame
//! comes topmost; its toolbar is the stop UI).
//!
//! Recovery: at startup the spool cache dir is scanned; leftover
//! spools are exposed via `get_recovery` / `recover_take` /
//! `discard_recovery` instead of being silently deleted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use croploop_capture::{BorderStatus, CaptureBackend};
use croploop_core::Region;
use croploop_encode::Quality;
use croploop_frame::{FrameEvent, FrameHandle, FrameIntent, FrameState};
use croploop_session::{
    auto_save_path, default_save_dir, encode_spool_file, parse_hotkey, quality_step_down,
    scan_recovery, settings_path, RecordSession, RecoveryOffer, SessionConfig, SessionEvent,
    SessionState, Settings, TakeResult,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder};

/// Capture backend for the controller's session. Windows uses
/// Windows Graphics Capture; other platforms get the synthetic
/// backend so the app (main window, recovery, re-export) still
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
    pub duration_ms: u64,
    pub dropped_frames: u64,
    pub frames: u64,
    pub size_bytes: u64,
    /// "Small" | "Balanced" | "Sharp"
    pub quality: String,
}

impl From<&TakeResult> for ResultInfo {
    fn from(t: &TakeResult) -> Self {
        Self {
            gif_path: t.gif_path.to_string_lossy().into_owned(),
            spool_path: t.spool_path.to_string_lossy().into_owned(),
            width: t.width,
            height: t.height,
            duration_ms: t.duration.as_millis() as u64,
            dropped_frames: t.dropped_frames,
            frames: t.frames,
            size_bytes: t.size_bytes,
            quality: quality_name(t.quality).to_string(),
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

/// Views hosted by the single main window. The backend requests a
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

/// Which view a startup window (if any) should show, and whether
/// one is needed at all. Welcome wins on first run; a recovery
/// offer opens its view; `--settings` / no-frame opens settings;
/// otherwise no webview exists in the idle path.
fn startup_view(onboarding_seen: bool, has_recovery: bool, want_frame: bool) -> Option<UiView> {
    if !onboarding_seen {
        Some(UiView::Welcome)
    } else if has_recovery {
        Some(UiView::Recovery)
    } else if !want_frame {
        Some(UiView::Settings)
    } else {
        None
    }
}

/// What closing the main window means. Encoding keeps the window
/// (progress + cancel live there); with a frame to fall back to,
/// closing only destroys the webview and the take stays available
/// on reopen; with no frame, closing quits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    KeepForEncoding,
    DestroyWindow,
    Quit,
}

fn close_action(encoding: bool, frame_alive: bool, quit_after_close: bool) -> CloseAction {
    if encoding {
        CloseAction::KeepForEncoding
    } else if frame_alive && !quit_after_close {
        CloseAction::DestroyWindow
    } else {
        CloseAction::Quit
    }
}

/// Full UI state: everything the single window renders from.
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
    /// Stop. Drives the control-bar mm:ss clock.
    pub elapsed_ms: u64,
    /// Frame-confirmed region size, for the resolution preset
    /// dropdown and size warnings. A requested preset size only
    /// appears here once the frame applies/clamps it and reports
    /// `RegionChanged`; until then this keeps the previous
    /// confirmed size. 0×0 when no frame has reported yet (e.g.
    /// `--settings` with no frame in this process).
    pub region_width: u32,
    pub region_height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsInfo {
    pub fps: u32,
    pub quality: String,
    pub cursor_enabled: bool,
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
    /// Whether the main window exists or is queued to be created.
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
    SaveSettings(SettingsInfo, Sender<Result<(), String>>),
    ReexportSmaller,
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

/// Frame border/toolbar state matching the controller phase.
/// Encoding/result/idle all show the idle frame; recording and
/// paused must be preserved (resize lock, pause/stop buttons)
/// whenever the frame is re-shown, e.g. when the main window is
/// closed mid-take.
fn frame_state_for_phase(phase: Phase) -> FrameState {
    match phase {
        Phase::Recording => FrameState::Recording,
        Phase::Paused => FrameState::Paused,
        Phase::Idle | Phase::Encoding | Phase::Result => FrameState::Idle,
    }
}

/// How long a control-bar preset resize may stay unconfirmed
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
        eprintln!("croploop: emit {event} to main window failed: {e}");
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
    }
}

/// Push the full UI state to the main window (if it exists). A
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

/// Show the single main window on `view`, creating it lazily.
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
fn show_main_window(app: &AppHandle, snapshot: &Arc<Mutex<Snapshot>>, view: UiView) {
    {
        let mut snap = snapshot.lock().expect("snapshot lock");
        snap.requested_view = view;
        snap.view_seq += 1;
        snap.window_open = true;
    }
    publish_ui_state(app, snapshot);
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        if let Some(window) = app.get_webview_window("main") {
            exclude_main_from_capture(&window);
            let _ = window.show();
            let _ = window.set_focus();
            return;
        }
        match WebviewWindowBuilder::new(&app, "main", WebviewUrl::App("index.html".into()))
            .title("CropLoop")
            .inner_size(760.0, 660.0)
            .min_inner_size(460.0, 480.0)
            .build()
        {
            Ok(window) => {
                exclude_main_from_capture(&window);
                let _ = window.set_focus();
            }
            Err(e) => eprintln!("croploop: creating main window failed: {e}"),
        }
    });
}

/// Keep CropLoop's own window out of the capture, like the frame:
/// a settings/result window overlapping the region must not appear
/// in the GIF. Idempotent; failure only logs.
fn exclude_main_from_capture(window: &tauri::WebviewWindow) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            // SAFETY: hwnd belongs to this live window.
            if let Err(e) = unsafe { croploop_capture::exclude_window_from_capture(hwnd.0) } {
                eprintln!("croploop: excluding main window from capture failed: {e}");
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Destroy the main window (never hide it: a hidden webview would
/// keep its RAM in the idle budget). Queued on the main thread
/// like creation, preserving operation order.
fn destroy_main_window(app: &AppHandle, snapshot: &Arc<Mutex<Snapshot>>) {
    snapshot.lock().expect("snapshot lock").window_open = false;
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        if let Some(window) = app.get_webview_window("main") {
            if let Err(e) = window.destroy() {
                eprintln!("croploop: destroying main window failed: {e}");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Frame thread
// ---------------------------------------------------------------------------

/// Spawn the native frame on its own thread. The callback forwards
/// intents to the controller; the handle + raw HWND are sent back
/// first so the controller can drive/exclude the window.
fn spawn_frame_thread(tx: Sender<ControllerCmd>) {
    std::thread::Builder::new()
        .name("croploop-frame".into())
        .spawn(move || {
            use croploop_frame::{FrameConfig, FrameWindow};
            let intent_tx = tx.clone();
            let mut frame = match FrameWindow::new(
                FrameConfig::default(),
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
    frame_alive: bool,
    frame_alive_flag: Arc<AtomicBool>,
    /// Whether this process should have a native frame at all
    /// (Windows, not `--settings`).
    want_frame: bool,
    hotkeys: Option<win::HotkeyControl>,
    /// Frame was closed while a take/result existed: quit once the
    /// main window is closed instead of lingering invisibly.
    quit_after_result_close: bool,
    /// Spool of the most recent take, for retry/re-export when the
    /// session object is gone (e.g. recovered take).
    last_spool: Option<PathBuf>,
    last_result: Option<ResultInfo>,
    spool_dir: PathBuf,
    pending_pump_error: Option<String>,
    /// Last region the frame reported; control-bar Record starts
    /// on it, exactly as the frame's own Record button would.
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
}

impl Controller {
    /// Show the main window on `view` (creating it lazily).
    fn show_view(&self, view: UiView) {
        show_main_window(&self.app, &self.snapshot, view);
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

    /// Surface an error to the user (main window, if open),
    /// log it, and remember it for Copy diagnostics. Consecutive
    /// duplicates are stored once so a repeating pump error cannot
    /// flood the list.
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
        emit_to_main(&self.app, "session-error", message.to_string());
        publish_ui_state(&self.app, &self.snapshot);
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
        // Startup window decision, in the one main window:
        // welcome on first run, recovery offer if a spool was
        // left behind, settings for --settings / no-frame, and
        // no webview at all in the normal frame-only idle path.
        if let Some(view) = startup_view(
            self.settings.onboarding_seen,
            !offers.is_empty(),
            self.want_frame,
        ) {
            self.show_view(view);
        }

        if self.want_frame {
            spawn_frame_thread(self.tx.clone());
        }

        loop {
            let recording = matches!(self.phase, Phase::Recording | Phase::Paused);
            let cmd = if recording {
                match self.rx.recv_timeout(Duration::from_millis(16)) {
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
                            self.frame_set_state(FrameState::Idle);
                        }
                    }
                }
            }
            if let Some(message) = self.pending_pump_error.take() {
                self.report_error(&message);
            }
            // Control-bar clock: republish ~4×/s while recording
            // (only when the window exists — no webview, no cost).
            // Paused is excluded: the clock is frozen then and the
            // pause transition already published it, so republishing
            // the identical full snapshot would only make the
            // frontend rebuild unchanged controls.
            if self.phase == Phase::Recording
                && self.last_elapsed_publish.elapsed() >= Duration::from_millis(250)
                && self.snapshot.lock().expect("snapshot lock").window_open
            {
                self.last_elapsed_publish = Instant::now();
                self.sync_snapshot();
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
                region,
            } => {
                self.frame = Some(handle);
                self.frame_hwnd = hwnd;
                self.frame_alive = true;
                self.frame_alive_flag.store(true, Ordering::SeqCst);
                // A fresh frame's initial region is confirmed;
                // any preset asked of a previous frame is moot.
                self.pending_region_size = None;
                self.note_region(region);
            }
            ControllerCmd::FrameFailed(message) => {
                eprintln!("croploop: native frame unavailable ({message}); opening settings");
                self.pending_region_size = None;
                self.frame_alive = false;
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
                    self.frame_set_state(FrameState::Idle);
                    self.begin_encode();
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
            ControllerCmd::SaveSettings(info, ack) => {
                let _ = ack.send(self.save_settings(info));
            }
            ControllerCmd::ReexportSmaller => self.reexport_smaller(),
            ControllerCmd::RetryEncode => self.retry_encode(),
            ControllerCmd::RecoverTake(path, ack) => {
                let _ = ack.send(self.recover_take(path));
            }
            ControllerCmd::DiscardRecovery(path) => self.discard_recovery(&path),
            ControllerCmd::MarkOnboardingSeen(ack) => {
                let _ = ack.send(self.set_onboarding_seen(true));
            }
            ControllerCmd::SetOnboardingSeen(seen, ack) => {
                let _ = ack.send(self.set_onboarding_seen(seen));
            }
            ControllerCmd::OpenSettings => self.show_view(UiView::Settings),
            ControllerCmd::CloseMainWindow => return self.close_main_window(),
            ControllerCmd::Transport(action) => self.on_transport(action),
            ControllerCmd::SetRegionSize { width, height, ack } => {
                let _ = ack.send(self.set_region_size(width, height));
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

    /// Remember the frame's region (control-bar Record target and
    /// preset dropdown). Only size reaches the snapshot: position
    /// changes while dragging must not spam the webview.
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
                        Some(region) => self.start_recording(region, true),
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
                    self.frame_set_state(FrameState::Idle);
                    self.begin_encode();
                }
            }
            TransportAction::Cancel => self.cancel_recording(),
        }
    }

    fn set_region_size(&mut self, width: u32, height: u32) -> Result<(), String> {
        validate_region_size(width, height)?;
        if matches!(self.phase, Phase::Recording | Phase::Paused) || self.encoding {
            return Err("region size is locked while recording".into());
        }
        match (&self.frame, self.frame_alive) {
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

    fn frame_set_state(&self, state: FrameState) {
        if let Some(frame) = &self.frame {
            frame.set_state(state);
        }
    }

    fn frame_show_idle(&mut self) {
        self.frame_set_state(FrameState::Idle);
        if self.frame_alive {
            if let Some(frame) = &self.frame {
                frame.show();
            }
        }
    }

    /// Show the frame in the state matching the current phase.
    /// Used when the main window goes away mid-take: forcing
    /// Idle there would unlock resize and drop pause/stop from
    /// the toolbar while capture continues.
    fn frame_show_current(&mut self) {
        self.frame_set_state(frame_state_for_phase(self.phase));
        if self.frame_alive {
            if let Some(frame) = &self.frame {
                frame.show();
            }
        }
    }

    /// Show the frame, respawning its thread if it was closed
    /// (e.g. Record again after closing the frame mid-take).
    fn show_or_respawn_frame(&mut self) {
        if !self.want_frame {
            return;
        }
        if self.frame_alive {
            self.frame_show_idle();
        } else {
            spawn_frame_thread(self.tx.clone());
        }
    }

    fn on_frame_event(&mut self, event: FrameEvent) -> bool {
        self.note_region(event.region);
        match event.intent {
            FrameIntent::Record => self.start_recording(event.region, false),
            FrameIntent::Pause => self.pause(),
            FrameIntent::Resume => self.resume(),
            FrameIntent::Stop => {
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    self.begin_encode();
                }
            }
            FrameIntent::Cancel => self.cancel_recording(),
            FrameIntent::Close => {
                self.pending_region_size = None;
                return self.on_frame_close();
            }
            FrameIntent::RegionChanged => {
                // Frame-confirmed region (note_region above has
                // stored it): any pending preset is now applied
                // or superseded by this reported region.
                self.pending_region_size = None;
                if matches!(self.phase, Phase::Recording | Phase::Paused) {
                    if let Some(session) = &mut self.session {
                        let crop = source_relative_crop(session, event.region);
                        session.set_crop(crop);
                    }
                }
            }
            FrameIntent::FrameClicked => {}
            FrameIntent::OpenSettings => self.show_view(UiView::Settings),
        }
        true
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
                // Quit when the main window closes; if it is not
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
                // the main window; let the user finish with it,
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

    /// Main-window X (and welcome "Get started"). Returns false
    /// when the app should quit. Closing the window never deletes
    /// a take: the spool/result stay in the snapshot and are
    /// shown again on reopen (and offered for recovery after a
    /// restart). "Done" / Record again / Delete are the explicit
    /// discard paths.
    fn close_main_window(&mut self) -> bool {
        match close_action(
            self.encoding,
            self.frame_alive,
            self.quit_after_result_close,
        ) {
            CloseAction::KeepForEncoding => {
                // Progress + cancel live in the result view.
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
        self.stop_hotkeys();
        self.quitting.store(true, Ordering::SeqCst);
        self.app.exit(0);
    }

    /// `keep_window`: control-bar Record keeps the main window
    /// open on the recording view (elapsed clock + transport);
    /// frame-toolbar Record keeps the previous behaviour below.
    fn start_recording(&mut self, region: Region, keep_window: bool) {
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
            self.frame_set_state(frame_state_for_phase(self.phase));
            return;
        }
        if self.want_frame && !self.frame_alive {
            // Never capture a retained region with no visible
            // frame (closed mid-take, or a Record intent queued
            // behind its close): there would be no pause/stop
            // surface. The old take is left untouched; Record
            // again reopens the frame explicitly.
            self.report_error(
                "the frame is closed — use Record again to reopen it before recording",
            );
            if keep_window {
                self.show_view(UiView::Result);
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
                self.frame_set_state(frame_state_for_phase(self.phase));
                if self.frame_alive {
                    if let Some(frame) = &self.frame {
                        frame.set_region_size(width, height);
                    }
                }
                if keep_window {
                    self.show_view(UiView::Result);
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
            self.frame_set_state(frame_state_for_phase(self.phase));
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
        // The frame is the recording surface. Close the main
        // window if it was showing the take/welcome; leave it if
        // the user is in settings/help/diagnostics/recovery so
        // unsaved edits are not thrown away. Control-bar Record
        // instead keeps the window on the recording view, where
        // the elapsed clock and transport live.
        if keep_window {
            self.show_view(UiView::Result);
        } else {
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
            self.frame_set_state(FrameState::Idle);
            self.show_view(UiView::Result);
            return;
        }
        // The backend now knows its monitor; convert the frame's
        // screen region to the source-relative crop (size unchanged)
        // and keep the frame itself out of the capture.
        let crop = source_relative_crop(&session, region);
        session.set_crop(crop);
        win::exclude_frame_from_capture(self.frame_hwnd);
        self.last_spool = session.spool_path().map(Path::to_path_buf);
        self.last_result = None;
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
        self.frame_set_state(FrameState::Recording);
        self.start_hotkeys();
    }

    fn pause(&mut self) {
        if self.phase != Phase::Recording {
            return;
        }
        if let Some(session) = &mut self.session {
            match session.pause() {
                Ok(()) if session.state() == SessionState::Encoding => {
                    // Cap hit while flushing the held frame; the
                    // CapStop event is queued too, begin_encode is
                    // guarded against running twice.
                    self.begin_encode();
                }
                Ok(()) => {
                    self.phase = Phase::Paused;
                    self.frame_set_state(FrameState::Paused);
                }
                Err(e) => self.report_error(&format!("pause failed: {e}")),
            }
        }
    }

    fn resume(&mut self) {
        if self.phase != Phase::Paused {
            return;
        }
        if let Some(session) = &mut self.session {
            match session.resume() {
                Ok(()) => {
                    self.phase = Phase::Recording;
                    self.frame_set_state(FrameState::Recording);
                }
                Err(e) => self.report_error(&format!("resume failed: {e}")),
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
        self.phase = Phase::Idle;
        self.snapshot.lock().expect("snapshot lock").elapsed_ms = 0;
        self.set_encode_status(EncodeStatus::Idle, None);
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
        // The dialog is modal on the controller thread; recording
        // has already stopped by the time this runs, and frame
        // intents queue harmlessly behind it.
        win::save_gif_dialog(self.frame_hwnd, &save_dir, &name)
    }

    /// Stop (if still recording) and encode on a worker thread.
    /// Safety-stop / cap / source-lost arrive here with the session
    /// already finalized to Encoding by the session itself.
    fn begin_encode(&mut self) {
        if self.encoding || self.session.is_none() {
            return;
        }
        if !matches!(
            self.session.as_ref().map(|s| s.state()),
            Some(SessionState::Recording | SessionState::Paused | SessionState::Encoding)
        ) {
            return;
        }
        self.stop_hotkeys();
        // Freeze the control-bar clock at the recorded duration;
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
        // Ask-first: choose the output path now that the spool is
        // closed. Cancelling keeps the spool; the result view
        // shows the cancelled state with Retry (which asks again).
        // The cancelled state is stored in the snapshot before the
        // window is shown, so a fresh webview renders it from its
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
                    self.frame_set_state(FrameState::Idle);
                    self.set_encode_status(EncodeStatus::Cancelled, None);
                    self.show_view(UiView::Result);
                    emit_to_main(&self.app, "encode-cancelled", ());
                    self.frame_show_idle();
                    return;
                }
            }
        }
        // Phase already Encoding (published above, pre-dialog).
        self.frame_set_state(FrameState::Idle);
        let session = self.session.take().expect("session checked above");
        self.spawn_session_encode(session, EncodeKind::Fresh);
    }

    fn spawn_session_encode(&mut self, session: RecordSession<Backend>, kind: EncodeKind) {
        let cancel = self.begin_encoding();
        let app = self.app.clone();
        let snapshot = self.snapshot.clone();
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("croploop-encode".into())
            .spawn(move || {
                let mut session = session;
                let mut progress = progress_reporter(&app, &snapshot, &cancel);
                let result = match kind {
                    EncodeKind::Fresh | EncodeKind::Retry => session.encode(&mut progress),
                    EncodeKind::Reexport => session.reexport_smaller(&mut progress),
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
        let cancel = self.begin_encoding();
        let app = self.app.clone();
        let snapshot = self.snapshot.clone();
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("croploop-encode".into())
            .spawn(move || {
                let mut progress = progress_reporter(&app, &snapshot, &cancel);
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
    /// flag for `cancel_encode`, open the main window on the
    /// result view (the one place Stop/retry/recovery/re-export
    /// all funnel through, so the window opens exactly once).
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
        self.show_view(UiView::Result);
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
        if let Some(session) = session {
            self.session = Some(*session);
        }
        match outcome {
            EncodeOutcome::Finished(info) => {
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
                // Frame idle and visible behind the main window.
                self.frame_show_idle();
            }
            EncodeOutcome::Cancelled => {
                // Spool is kept; retry_encode / re-export still work.
                // Status is snapshot state, and the window is shown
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
                SessionState::Recording => self.frame_set_state(FrameState::Recording),
                SessionState::Paused => self.frame_set_state(FrameState::Paused),
                SessionState::Idle => self.frame_set_state(FrameState::Idle),
                SessionState::Encoding | SessionState::Result => {}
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
            // Keep the progress view; cancel_encode is the way out.
            self.show_view(UiView::Result);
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
        {
            let mut snap = self.snapshot.lock().expect("snapshot lock");
            snap.result = None;
            // The take is gone; its frozen clock must not linger
            // in the control bar (discard_result_spool does the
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

    fn reexport_smaller(&mut self) {
        if self.encoding || matches!(self.phase, Phase::Recording | Phase::Paused) {
            return;
        }
        if let Some(session) = self.session.take() {
            if session.state() == SessionState::Result {
                self.phase = Phase::Encoding;
                self.spawn_session_encode(session, EncodeKind::Reexport);
                return;
            }
            self.session = Some(session);
        }
        // No session (recovered take): step quality down ourselves,
        // thinning when already Small, writing over the same GIF
        // (encode_spool_file only replaces it on success).
        if let Some(info) = self.last_result.clone() {
            let current = parse_quality(&info.quality).unwrap_or(Quality::Balanced);
            let (quality, thin) = match quality_step_down(current) {
                Some(q) => (q, false),
                None => (Quality::Small, true),
            };
            self.phase = Phase::Encoding;
            self.spawn_file_encode(
                PathBuf::from(&info.spool_path),
                PathBuf::from(&info.gif_path),
                quality,
                thin,
            );
        } else {
            self.report_error("nothing to re-export");
        }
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
                // the spool and the cancelled/retry state. Publish
                // Encoding before the modal dialogue blocks this
                // thread so the control bar locks (as in
                // begin_encode); a Record queued behind the
                // dialogue is still rejected afterwards by the
                // unsaved-take guard in start_recording.
                if self.settings.ask_first {
                    self.phase = Phase::Encoding;
                    self.sync_snapshot();
                    match self.choose_output_path() {
                        Some(path) => session.set_output_path(Some(path)),
                        None => {
                            self.session = Some(session);
                            self.phase = if self.last_result.is_some() {
                                Phase::Result
                            } else {
                                Phase::Idle
                            };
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
                self.phase = Phase::Encoding;
                self.sync_snapshot();
                let Some(out) = self.choose_output_path() else {
                    self.phase = if self.last_result.is_some() {
                        Phase::Result
                    } else {
                        Phase::Idle
                    };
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
        // so cancelling the ask-first dialog keeps the offer.
        // Publish Encoding first so the control bar locks while
        // the modal dialogue blocks this thread; a Record queued
        // behind it cannot discard an unsaved take afterwards
        // (start_recording guard) and the offer itself is only
        // consumed once a path is chosen.
        self.phase = Phase::Encoding;
        self.sync_snapshot();
        let restore_phase = if self.last_result.is_some() {
            Phase::Result
        } else {
            Phase::Idle
        };
        let Some(out) = self.choose_output_path() else {
            self.phase = restore_phase;
            return Err("save dialogue cancelled; recording kept for recovery".into());
        };
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    self.phase = restore_phase;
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

    fn save_settings(&mut self, info: SettingsInfo) -> Result<(), String> {
        let quality = parse_quality(&info.quality)
            .ok_or_else(|| format!("unknown quality {:?}", info.quality))?;
        let settings = Settings {
            fps: info.fps,
            quality,
            cursor_enabled: info.cursor_enabled,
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
        self.snapshot.lock().expect("snapshot lock").settings = SettingsInfo::from(&self.settings);
        Ok(())
    }

    fn set_onboarding_seen(&mut self, seen: bool) -> Result<(), String> {
        if self.settings.onboarding_seen == seen {
            return Ok(());
        }
        self.settings.onboarding_seen = seen;
        let path = settings_path().ok_or("no config directory on this system")?;
        self.settings
            .save(&path)
            .map_err(|e| format!("saving settings to {} failed: {e}", path.display()))?;
        self.snapshot.lock().expect("snapshot lock").settings = SettingsInfo::from(&self.settings);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum EncodeKind {
    Fresh,
    Retry,
    Reexport,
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

/// Progress closure for encode workers: updates the snapshot, emits
/// `encode-progress` (throttled to ~20/s plus the final tick), and
/// returns false once cancellation is requested.
fn progress_reporter(
    app: &AppHandle,
    snapshot: &Arc<Mutex<Snapshot>>,
    cancel: &Arc<AtomicBool>,
) -> impl FnMut(u64, u64) -> bool {
    let app = app.clone();
    let snapshot = snapshot.clone();
    let cancel = cancel.clone();
    let mut last_emit = Instant::now() - Duration::from_millis(100);
    move |frames_done, frames_total| {
        {
            let mut snap = snapshot.lock().expect("snapshot lock");
            snap.frames_done = frames_done;
            snap.frames_total = frames_total;
        }
        if frames_done >= frames_total || last_emit.elapsed() >= Duration::from_millis(50) {
            last_emit = Instant::now();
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

/// Full UI state for the single main window (see `UiStateInfo`).
#[tauri::command]
fn get_ui_state(shared: State<'_, Shared>) -> UiStateInfo {
    ui_state(&shared.snapshot)
}

/// Frontend reports the view it is showing (user navigation), so
/// backend decisions (e.g. closing the window when recording
/// starts) respect unsaved settings edits.
#[tauri::command]
fn report_view(view: String, shared: State<'_, Shared>) {
    if let Some(view) = UiView::parse(&view) {
        shared.snapshot.lock().expect("snapshot lock").current_view = view;
    }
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

/// Start re-exporting one quality step smaller on the encode
/// worker. Returns the *current* result immediately; the new one
/// arrives via `encode-progress` / `encode-finished` events (and
/// `get_encode_state` / `get_result`). Blocking the command thread
/// for a full encode would freeze IPC, so this is deliberately
/// fire-and-report.
#[tauri::command]
fn reexport_smaller(shared: State<'_, Shared>) -> Result<ResultInfo, String> {
    let snap = shared.snapshot();
    let current = snap.result.ok_or("no result to re-export")?;
    if snap.encoding {
        return Err("encoding already in progress".into());
    }
    shared.send(ControllerCmd::ReexportSmaller);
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
/// frame. Merely closing the window keeps the take available.
#[tauri::command]
fn close_result(shared: State<'_, Shared>) {
    shared.send(ControllerCmd::CloseResult);
}

#[tauri::command]
fn get_settings(shared: State<'_, Shared>) -> SettingsInfo {
    shared.snapshot().settings
}

/// Persist settings; they apply from the next recording.
/// Resolves only with the actual outcome, like `recover_take`:
/// `async` + no ack timeout, so a slow controller (busy behind a
/// save dialogue, say) can never commit after the frontend has
/// already reported failure and kept its older acknowledged
/// settings as the base for the next patch. If the controller
/// is gone the ack sender is dropped with the command and this
/// rejects instead of hanging.
#[tauri::command(async)]
fn save_settings(settings: SettingsInfo, shared: State<'_, Shared>) -> Result<(), String> {
    let (ack_tx, ack_rx) = mpsc::channel();
    shared.send(ControllerCmd::SaveSettings(settings, ack_tx));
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
        "settings: fps={}, quality={}, cursor={}, ask_first={}, pause_hotkey={}, stop_hotkey={}\n",
        settings.fps,
        settings.quality,
        settings.cursor_enabled,
        settings.ask_first,
        settings.pause_hotkey,
        settings.stop_hotkey,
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

/// Control-bar transport. Record starts on the frame's current
/// region and keeps the main window open (clock + transport);
/// pause/resume/stop/cancel mirror the frame toolbar and hotkeys.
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

/// Control-bar resolution preset: resize the frame region. The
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
                frame_alive: false,
                frame_alive_flag: frame_alive,
                want_frame,
                hotkeys: None,
                quit_after_result_close: false,
                last_spool: None,
                last_result: None,
                spool_dir,
                pending_pump_error: None,
                last_region: None,
                pending_region_size: None,
                last_elapsed_publish: Instant::now(),
            };
            // The controller decides whether a startup window is
            // needed (welcome / recovery / settings) after its
            // recovery scan; normally no webview is created.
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
            // No windows is the normal idle state (native frame
            // only); only an explicit quit may exit.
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
    fn startup_window_is_lazy_and_single_purpose() {
        // First run: welcome, frame or not.
        assert_eq!(startup_view(false, false, true), Some(UiView::Welcome));
        assert_eq!(startup_view(false, true, true), Some(UiView::Welcome));
        // Recovery offer opens its view in the same window.
        assert_eq!(startup_view(true, true, true), Some(UiView::Recovery));
        // --settings / no frame: settings.
        assert_eq!(startup_view(true, false, false), Some(UiView::Settings));
        // Normal Windows idle: no webview at all.
        assert_eq!(startup_view(true, false, true), None);
    }

    #[test]
    fn closing_main_window_never_strands_or_loses_a_take() {
        // Encoding: progress/cancel must stay reachable.
        assert_eq!(
            close_action(true, true, false),
            CloseAction::KeepForEncoding
        );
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
    fn frame_state_matches_phase_so_close_mid_take_keeps_controls() {
        // Closing the main window while recording/paused must
        // not drop the frame to Idle (resize unlock, no
        // pause/stop); every non-take phase shows Idle.
        assert_eq!(
            frame_state_for_phase(Phase::Recording),
            FrameState::Recording
        );
        assert_eq!(frame_state_for_phase(Phase::Paused), FrameState::Paused);
        assert_eq!(frame_state_for_phase(Phase::Idle), FrameState::Idle);
        assert_eq!(frame_state_for_phase(Phase::Encoding), FrameState::Idle);
        assert_eq!(frame_state_for_phase(Phase::Result), FrameState::Idle);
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
}
