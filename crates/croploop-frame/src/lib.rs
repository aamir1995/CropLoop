//! CropLoop native capture shell: selection rectangle, floating
//! toolbar and drag-select overlay (beta.3 shell redesign).
//!
//! Three native windows, no webview in the capture path:
//!
//! * **Selection rectangle** — always-on-top, dotted dual-contrast
//!   border with corner/edge handles and a live size readout. The
//!   recorded interior is *not part of the window at all* (Windows:
//!   `SetWindowRgn` with a hollow interior, proven in Spike 1), so
//!   clicks inside go to the app underneath by construction. Only
//!   the border ring, the handle hit targets and the corner tag /
//!   size readout pill overlap the interior edge. While recording
//!   the border turns red and an elapsed-seconds tag sits on the
//!   top-left corner (amber while paused); resize is locked while
//!   recording/paused, moving is not.
//! * **Floating toolbar** — single-row native window, draggable,
//!   independent of the rectangle. Idle layout is
//!   `[drag] [mode] [preset] [Record] [fps] [quality] [cursor]
//!   [delay] [gear] [close]`; it morphs in place for countdown,
//!   recording (`[Stop] [Pause] [elapsed] [~size]`), paused
//!   (`[Resume] [Stop] [elapsed]`) and encoding (progress +
//!   Cancel). Dropdowns are native menus whose item text carries
//!   the file-size / quality warnings. A welcome prompt and toasts
//!   appear as strips above the row; custom size entry appears as
//!   a strip below it.
//! * **Drag-select overlay** — full-monitor translucent dim with a
//!   crosshair for startup / re-select, and a hover-highlight
//!   variant for window mode. Esc cancels (restoring any previous
//!   region); Esc with no previous region asks the app to close.
//!
//! This crate owns geometry, state and user *intents* only. The
//! app receives [`FrameEvent`]s and decides what Record/Pause/Stop
//! mean; it drives the display back through [`FrameHandle`]
//! setters (`set_toolbar_state`, `set_elapsed`,
//! `set_size_estimate`, `set_encoding_progress`, `show_toast`,
//! `set_welcome_prompt`, …). Two behaviours are owned here:
//!
//! * **Delayed start**: pressing Record on the toolbar with a
//!   delay set runs the countdown on the rectangle and toolbar
//!   here, then emits `Record`. The app must not delay again.
//!   (A record started elsewhere, e.g. by hotkey, is not delayed
//!   by this crate; `event.settings.delay_secs` is available if
//!   the app wants to apply it there.) Cancelling the countdown
//!   (toolbar Cancel or Esc) settles back to Idle locally and
//!   emits nothing: the countdown is frame-local, so the app
//!   never saw it start, and an emitted `Cancel` would invite a
//!   delayed Idle answer that could kill a new countdown the
//!   user started in the meantime. `Cancel` is only emitted for
//!   a recording discard and for encoding.
//! * **Stop / encoding Cancel are not optimistic**: Stop leaves
//!   the toolbar in Recording/Paused until the app answers with
//!   `set_toolbar_state(Encoding)` (or `Idle`), and Cancel during
//!   encoding leaves it in Encoding until the app settles. Record,
//!   Pause and Resume are optimistic, as before; if the app
//!   rejects one it corrects the display with a setter.
//!
//! Quick settings (mode/preset/fps/quality/cursor/delay) apply
//! immediately in the toolbar and are reported as intents for the
//! app to persist; they lock while a take is in progress. The app
//! seeds persisted values through [`FrameConfig::settings`] or
//! [`FrameHandle::set_toolbar_settings`] (which emits nothing).
//! Preset choices emit `PresetChanged` (requested size) followed
//! by `RegionChanged` (size actually applied after clamping);
//! only the latter is a confirmed recording region.

use croploop_core::Region;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{FrameHandle, FrameWindow};

/// `WM_APP + 7`: posted to the selection window to show it and
/// bring it topmost. Used by [`FrameHandle::show`] and by a second
/// CropLoop process relaunching while the first is already running
/// (single-instance handoff): the second process finds the
/// `CropLoopFrame` window class and posts this message, then
/// exits. The numeric value is part of the cross-process contract;
/// do not renumber. (`WM_APP` is `0x8000`.) `wParam == 1`
/// additionally asks the app to open its settings/help surface
/// (relaunch with `--settings`); any other wParam is a plain show.
pub const WM_APP_SHOW: u32 = 0x8000 + 7;

/// Capture state shown by the rectangle border and toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameState {
    #[default]
    Idle,
    /// Delayed start counting down; region already fixed.
    Countdown,
    Recording,
    Paused,
    /// Encoding after Stop; the rectangle is hidden.
    Encoding,
}

impl FrameState {
    /// Resize (and quick settings) are locked while a take is in
    /// progress; moving the rectangle is not.
    pub fn resize_locked(self) -> bool {
        self != FrameState::Idle
    }
}

/// Toolbar morph state. Mirrors [`FrameState`]; kept as its own
/// type because the toolbar is the surface the app drives with
/// [`FrameHandle::set_toolbar_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolbarState {
    #[default]
    Idle,
    Countdown,
    Recording,
    Paused,
    Encoding,
}

impl From<FrameState> for ToolbarState {
    fn from(state: FrameState) -> Self {
        match state {
            FrameState::Idle => ToolbarState::Idle,
            FrameState::Countdown => ToolbarState::Countdown,
            FrameState::Recording => ToolbarState::Recording,
            FrameState::Paused => ToolbarState::Paused,
            FrameState::Encoding => ToolbarState::Encoding,
        }
    }
}

impl From<ToolbarState> for FrameState {
    fn from(state: ToolbarState) -> Self {
        match state {
            ToolbarState::Idle => FrameState::Idle,
            ToolbarState::Countdown => FrameState::Countdown,
            ToolbarState::Recording => FrameState::Recording,
            ToolbarState::Paused => FrameState::Paused,
            ToolbarState::Encoding => FrameState::Encoding,
        }
    }
}

/// How the recording region is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    Region,
    Window,
    FullScreen,
}

impl CaptureMode {
    pub fn label(self) -> &'static str {
        match self {
            CaptureMode::Region => "Region",
            CaptureMode::Window => "Window",
            CaptureMode::FullScreen => "Full screen",
        }
    }

    /// Next mode in menu order, wrapping. The M key cycles
    /// through these so the mode stays reachable even when a
    /// very narrow work area leaves the Mode control cramped.
    pub fn next(self) -> Self {
        match self {
            CaptureMode::Region => CaptureMode::Window,
            CaptureMode::Window => CaptureMode::FullScreen,
            CaptureMode::FullScreen => CaptureMode::Region,
        }
    }
}

/// Encoder quality choice shown in the toolbar. The app maps this
/// to its encoder settings; the frame only carries the choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityChoice {
    Small,
    #[default]
    Balanced,
    Sharp,
}

impl QualityChoice {
    pub fn label(self) -> &'static str {
        match self {
            QualityChoice::Small => "Small",
            QualityChoice::Balanced => "Balanced",
            QualityChoice::Sharp => "Sharp",
        }
    }
}

/// Quick settings shown in the toolbar. Seeded by the app,
/// changed by the user through the toolbar, reported back on
/// every [`FrameEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarSettings {
    pub mode: CaptureMode,
    /// One of [`FPS_OPTIONS`]; other values are normalised to 10.
    pub fps: u32,
    pub quality: QualityChoice,
    /// Show the cursor in the recording.
    pub cursor: bool,
    /// Delayed start in seconds; one of [`DELAY_OPTIONS`].
    pub delay_secs: u32,
}

impl Default for ToolbarSettings {
    fn default() -> Self {
        Self {
            mode: CaptureMode::Region,
            fps: 10,
            quality: QualityChoice::Balanced,
            cursor: true,
            delay_secs: 0,
        }
    }
}

impl ToolbarSettings {
    /// Clamp fps/delay to the offered options.
    pub fn normalised(self) -> Self {
        Self {
            fps: normalise_fps(self.fps),
            delay_secs: normalise_delay(self.delay_secs),
            ..self
        }
    }
}

/// What the user asked for. Intents only — no recording happens
/// here. Payload intents carry the new value; the event also
/// carries the full [`ToolbarSettings`] snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameIntent {
    Record,
    Pause,
    Resume,
    Stop,
    /// Stop and discard the take, or cancel encoding (the app
    /// keeps the spool and offers retry/discard). Interpret by
    /// phase. Cancelling a delayed-start countdown does not
    /// emit this: the countdown is frame-local and settles to
    /// Idle here (see crate docs).
    Cancel,
    Close,
    /// Region moved/resized/preset/numeric entry/selection; the
    /// event region is the size actually applied.
    RegionChanged,
    /// Border, tag or empty toolbar clicked (also used by the
    /// self-test to prove those clicks land on the frame).
    FrameClicked,
    /// Open the app's settings/help surface (relaunch handoff).
    OpenSettings,
    /// Toolbar gear: open the gear sheet.
    Gear,
    ModeChanged(CaptureMode),
    /// Preset or custom size requested; a `RegionChanged` with
    /// the applied size follows immediately.
    PresetChanged {
        width: u32,
        height: u32,
    },
    FpsChanged(u32),
    QualityChanged(QualityChoice),
    CursorChanged(bool),
    DelayChanged(u32),
    /// Welcome prompt dismissed.
    WelcomeDismissed {
        dont_show_again: bool,
    },
    /// Drag-select / window pick cancelled with Esc; the previous
    /// region (and mode) has been restored.
    SelectionCancelled,
    /// Toolbar dragged to a new position: top-left of the main
    /// row in physical px, excluding any temporary strip above
    /// it (toast/welcome), so a persisted position restores the
    /// row to the same place whether or not a strip is showing.
    /// Same convention as [`FrameEvent::toolbar_position`] and
    /// [`FrameConfig::toolbar_position`]; persist per monitor if
    /// desired.
    ToolbarMoved {
        x: i32,
        y: i32,
    },
}

/// Event delivered to the app callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEvent {
    pub intent: FrameIntent,
    pub region: Region,
    pub state: FrameState,
    pub settings: ToolbarSettings,
    /// Toolbar main-row top-left in physical px at event time,
    /// excluding any temporary strip above the row (toast /
    /// welcome). This is the stable position to persist: the
    /// window top moves up while a strip is showing, the row
    /// does not. Same convention as
    /// [`FrameIntent::ToolbarMoved`] and
    /// [`FrameConfig::toolbar_position`].
    pub toolbar_position: (i32, i32),
}

/// Valid state transition for an intent, or `None` if the intent
/// is not available in `state` (control drawn disabled, click
/// ignored). Quick settings and mode changes are idle-only.
/// `Stop` and encoding `Cancel` return the state the app is
/// expected to settle into, but the toolbar does not morph until
/// the app confirms with a setter (see crate docs).
pub fn transition(state: FrameState, intent: FrameIntent) -> Option<FrameState> {
    use FrameIntent as I;
    use FrameState as S;
    match (state, intent) {
        (S::Idle, I::Record) => Some(S::Recording),
        (S::Recording, I::Pause) => Some(S::Paused),
        (S::Paused, I::Resume) => Some(S::Recording),
        (S::Recording | S::Paused, I::Stop | I::Cancel) => Some(S::Idle),
        (S::Countdown | S::Encoding, I::Cancel) => Some(S::Idle),
        (
            S::Idle,
            I::ModeChanged(_)
            | I::PresetChanged { .. }
            | I::FpsChanged(_)
            | I::QualityChanged(_)
            | I::CursorChanged(_)
            | I::DelayChanged(_),
        ) => Some(S::Idle),
        (
            _,
            I::Close
            | I::RegionChanged
            | I::FrameClicked
            | I::OpenSettings
            | I::Gear
            | I::WelcomeDismissed { .. }
            | I::SelectionCancelled
            | I::ToolbarMoved { .. },
        ) => Some(state),
        _ => None,
    }
}

/// Size presets offered in the toolbar preset dropdown, plus a
/// Custom numeric entry in the menu itself.
pub const PRESETS: [(u32, u32); 4] = [(640, 360), (800, 450), (1280, 720), (1920, 1080)];

/// Frame rates offered in the toolbar. The default stays 10
/// (see [`ToolbarSettings::default`]); 30 is the cap, and the
/// high rates carry large-file warnings in the menu (see
/// [`fps_menu_label`]).
pub const FPS_OPTIONS: [u32; 7] = [5, 10, 12, 15, 20, 24, 30];

/// Delayed-start options in seconds (0 = off).
pub const DELAY_OPTIONS: [u32; 3] = [0, 3, 5];

/// Smallest recorded region; below this the toolbar stops fitting
/// and GIFs stop being useful. Drag selections smaller than this
/// are discarded with a hint.
pub const MIN_REGION: (u32, u32) = (160, 90);

pub fn normalise_fps(fps: u32) -> u32 {
    if FPS_OPTIONS.contains(&fps) {
        fps
    } else {
        10
    }
}

pub fn normalise_delay(delay_secs: u32) -> u32 {
    if DELAY_OPTIONS.contains(&delay_secs) {
        delay_secs
    } else {
        0
    }
}

/// One countdown second elapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountdownTick {
    Remaining(u32),
    Start,
}

pub fn countdown_tick(remaining: u32) -> CountdownTick {
    match remaining.checked_sub(1) {
        Some(0) | None => CountdownTick::Start,
        Some(next) => CountdownTick::Remaining(next),
    }
}

/// Delayed-start countdown state, owned by the frame. Pure
/// logic so the invalidation rules are testable off Windows:
/// a tick only counts while the frame is still in
/// [`FrameState::Countdown`] with a live countdown. Cancelling,
/// or the app settling the state elsewhere (e.g. `Encoding`
/// pushed during the countdown), invalidates it, so a late
/// timer tick can never start a take; and finishing disarms it,
/// so `Record` is emitted exactly once.
///
/// The shell drives it by deadline ([`CountdownTimer::start_at`]
/// and [`CountdownTimer::poll`]), not by counting timer messages:
/// `WM_TIMER` is a low-priority message that Windows only
/// delivers when the queue is otherwise empty, so a countdown
/// that merely decrements once per delivered tick can stall at
/// its first displayed second under a busy queue (the beta.3
/// hardware report: stuck on "Recording in 3…"). Polling
/// against a deadline makes coalesced, late or entirely
/// missing timer messages harmless — the first poll at or past
/// the deadline starts the take, however many ticks were lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CountdownTimer {
    remaining: Option<u32>,
    /// Deadline on the caller's monotonic millisecond clock,
    /// when armed with [`CountdownTimer::start_at`].
    ends_at_ms: Option<u64>,
}

impl CountdownTimer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Arm (or re-arm) the countdown for `secs` seconds,
    /// driven by one [`CountdownTimer::tick`] per second.
    pub fn start(&mut self, secs: u32) {
        self.remaining = Some(secs);
        self.ends_at_ms = None;
    }

    /// Arm (or re-arm) the countdown for `secs` seconds from
    /// `now_ms` on a monotonic millisecond clock, driven by
    /// [`CountdownTimer::poll`].
    pub fn start_at(&mut self, secs: u32, now_ms: u64) {
        self.remaining = Some(secs);
        self.ends_at_ms = Some(now_ms.saturating_add(u64::from(secs) * 1_000));
    }

    /// Invalidate the countdown: user cancel, or the state was
    /// settled elsewhere. Later ticks/polls are stale.
    pub fn cancel(&mut self) {
        self.remaining = None;
        self.ends_at_ms = None;
    }

    /// Seconds left to display, or `None` when no countdown is
    /// live.
    pub fn remaining(&self) -> Option<u32> {
        self.remaining
    }

    pub fn is_active(&self) -> bool {
        self.remaining.is_some()
    }

    /// One timer second elapsed in frame state `state`.
    /// `Some(Remaining)` updates the display, `Some(Start)`
    /// means emit `Record` now, and `None` is a stale tick
    /// (cancelled, superseded, or already finished) that must
    /// emit nothing.
    pub fn tick(&mut self, state: FrameState) -> Option<CountdownTick> {
        if state != FrameState::Countdown {
            self.cancel();
            return None;
        }
        let remaining = self.remaining?;
        match countdown_tick(remaining) {
            CountdownTick::Remaining(next) => {
                self.remaining = Some(next);
                Some(CountdownTick::Remaining(next))
            }
            CountdownTick::Start => {
                self.cancel();
                Some(CountdownTick::Start)
            }
        }
    }

    /// Deadline-driven check at `now_ms` in frame state
    /// `state`. `Some(Remaining)` means the displayed second
    /// changed, `Some(Start)` means emit `Record` now, and
    /// `None` means nothing to do (no displayed change yet, or
    /// a stale poll after cancel/supersede/finish). Unlike
    /// [`CountdownTimer::tick`], lost or coalesced wakeups do
    /// not lose seconds: a first poll seconds past the deadline
    /// still returns `Start`, exactly once.
    pub fn poll(&mut self, state: FrameState, now_ms: u64) -> Option<CountdownTick> {
        if state != FrameState::Countdown {
            self.cancel();
            return None;
        }
        let ends_at_ms = self.ends_at_ms?;
        if now_ms >= ends_at_ms {
            self.cancel();
            return Some(CountdownTick::Start);
        }
        // Whole seconds still to display, rounding up: 2.5 s
        // left displays as 3 until the 2.0 s boundary.
        let left_ms = ends_at_ms - now_ms;
        let secs_left = u32::try_from(left_ms.div_ceil(1_000)).unwrap_or(u32::MAX);
        if self.remaining == Some(secs_left) {
            None
        } else {
            self.remaining = Some(secs_left);
            Some(CountdownTick::Remaining(secs_left))
        }
    }

    /// [`CountdownTimer::poll`] for a shell that may already
    /// have closed. Closing the shell disarms the countdown,
    /// but a host can still call its poll entry point
    /// afterwards (a pump loop that outlives the shell, a
    /// queued wakeup): that poll must emit nothing — in
    /// particular no `Start`, even past the deadline — and
    /// must leave the timer disarmed so no later poll can
    /// start a take from the closed shell either.
    pub fn poll_unless_destroyed(
        &mut self,
        state: FrameState,
        shell_destroyed: bool,
        now_ms: u64,
    ) -> Option<CountdownTick> {
        if shell_destroyed {
            self.cancel();
            return None;
        }
        self.poll(state, now_ms)
    }

    /// Milliseconds from `now_ms` until the next displayed
    /// second changes or the deadline lands, for arming a
    /// message-loop wait timeout. `None` when no deadline is
    /// armed; `Some(0)` when the deadline is already due.
    pub fn ms_until_next_change(&self, now_ms: u64) -> Option<u64> {
        let ends_at_ms = self.ends_at_ms?;
        if now_ms >= ends_at_ms {
            return Some(0);
        }
        let left_ms = ends_at_ms - now_ms;
        let secs_left = left_ms.div_ceil(1_000);
        Some(left_ms - (secs_left - 1) * 1_000)
    }
}

/// Whether a state pushed by the app must be ignored because a
/// frame-local countdown is live. The countdown is owned by
/// the frame and emits nothing when it starts, so the app is
/// still Idle throughout it: an `Idle` push landing during the
/// countdown is necessarily stale/uninformed (a show/re-show
/// settle, a delayed answer to an earlier intent) and applying
/// it would cancel the countdown and kill its timer. Any other
/// pushed state (a take started or settled elsewhere, e.g.
/// `Recording`/`Encoding`) is informed and supersedes the
/// countdown as before. Cancelling stays with the toolbar
/// Cancel control and Esc, which settle locally.
pub fn countdown_survives_state_push(
    current: FrameState,
    pushed: FrameState,
    countdown_active: bool,
) -> bool {
    countdown_active && current == FrameState::Countdown && pushed == FrameState::Idle
}

/// `00:07`, or `1:02:03` past an hour.
pub fn format_elapsed(total_secs: u64) -> String {
    let (h, m, s) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Approximate size for the recording toolbar, e.g. `~1.8 MB`.
pub fn format_size_estimate(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= MB {
        format!("~{:.1} MB", b / MB)
    } else if b >= KB {
        format!("~{:.0} KB", b / KB)
    } else {
        format!("~{bytes} B")
    }
}

/// Approximate finished-size range for the recording toolbar,
/// e.g. `~1.2–2.4 MB`. A range is the honest label: the
/// spool-to-GIF ratio varies several-fold with content, so a
/// single figure promised precision the estimate does not have.
pub fn format_size_estimate_range(low: u64, high: u64) -> String {
    let (low, high) = (low.min(high), low.max(high));
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    if high as f64 >= MB {
        format!("~{:.1}–{:.1} MB", low as f64 / MB, high as f64 / MB)
    } else if high as f64 >= KB {
        format!("~{:.0}–{:.0} KB", low as f64 / KB, high as f64 / KB)
    } else {
        format!("~{low}–{high} B")
    }
}

/// Live size readout on the rectangle, e.g. `1280 × 720`.
pub fn format_size_readout(region: Region) -> String {
    format!("{} × {}", region.width, region.height)
}

fn area_at_least(region: Region, width: u32, height: u32) -> bool {
    region.width >= width && region.height >= height
}

/// File-size warning for a preset, shown in the menu item text.
pub fn preset_warning(preset: (u32, u32)) -> Option<&'static str> {
    let region = Region::new(0, 0, preset.0, preset.1);
    if area_at_least(region, 1920, 1080) {
        Some("very large files")
    } else if area_at_least(region, 1280, 720) {
        Some("large files")
    } else {
        None
    }
}

/// Preset dropdown item text, warning included.
pub fn preset_menu_label(preset: (u32, u32)) -> String {
    match preset_warning(preset) {
        Some(warning) => format!("{} × {} — {warning}", preset.0, preset.1),
        None => format!("{} × {}", preset.0, preset.1),
    }
}

/// Quality warning for the current region, shown in the menu.
pub fn quality_warning(quality: QualityChoice, region: Region) -> Option<&'static str> {
    match quality {
        // Small keeps full size with gentler compression
        // (beta.6); the cost is smoothness, not resolution.
        QualityChoice::Small => Some("full size, less smooth"),
        QualityChoice::Balanced => None,
        QualityChoice::Sharp => {
            if area_at_least(region, 1280, 720) {
                Some("very large files at this size")
            } else {
                Some("larger files")
            }
        }
    }
}

/// Quality dropdown item text, warning included.
pub fn quality_menu_label(quality: QualityChoice, region: Region) -> String {
    match quality_warning(quality, region) {
        Some(warning) => format!("{} — {warning}", quality.label()),
        None => quality.label().to_string(),
    }
}

/// Full-screen warning for a monitor-sized region, or `None` for
/// small monitors. Shown as a toast when the mode is chosen and
/// in the preset tooltip while the mode is active.
pub fn fullscreen_warning(region: Region) -> Option<&'static str> {
    if area_at_least(region, 3840, 2160) {
        Some(
            "Full screen at this size makes very large files — consider Small quality or fewer fps",
        )
    } else if area_at_least(region, 1920, 1080) {
        Some("Full screen makes large files — consider Small quality or fewer fps")
    } else {
        None
    }
}

/// File-size warning for a frame rate, shown in the menu item
/// text. Higher rates capture more frames per second, so the
/// GIF grows roughly in step; 24/30 carry the large-file
/// warning the beta.4 spec asks for.
pub fn fps_warning(fps: u32) -> Option<&'static str> {
    match fps {
        30.. => Some("very large files"),
        24..=29 => Some("large files"),
        20..=23 => Some("larger files"),
        _ => None,
    }
}

/// Frame-rate dropdown item text, warning included.
pub fn fps_menu_label(fps: u32) -> String {
    match fps_warning(fps) {
        Some(warning) => format!("{fps} fps — {warning}"),
        None => format!("{fps} fps"),
    }
}

/// Delay dropdown item text.
pub fn delay_menu_label(delay_secs: u32) -> String {
    match delay_secs {
        0 => "Off".to_string(),
        secs => format!("{secs} s"),
    }
}

/// Selection padding and toolbar height in physical px at the
/// current DPI. `border` is the ring around the recorded region
/// that belongs to the selection window (dotted border, handle
/// hit targets, move drag); the interior hole is exactly the
/// region. Base values at 96 DPI: 14 px ring, 44 px toolbar row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetrics {
    pub border: i32,
    pub toolbar: i32,
}

impl FrameMetrics {
    pub fn for_dpi(dpi: u32) -> Self {
        let scale = f64::from(dpi.max(48)) / 96.0;
        Self {
            border: ((14.0 * scale).round() as i32).max(7),
            toolbar: ((44.0 * scale).round() as i32).max(26),
        }
    }

    /// Drawn handle square size (centred on corners/edge mids).
    pub fn handle_drawn(self) -> i32 {
        ((10.0 * f64::from(self.toolbar) / 44.0).round() as i32).max(6)
    }

    /// Handle hit target size: deliberately larger than drawn.
    pub fn handle_hit(self) -> i32 {
        ((26.0 * f64::from(self.toolbar) / 44.0).round() as i32).max(14)
    }

    /// Scale a 96-DPI design value by the toolbar height.
    pub fn scaled(self, value: f64) -> i32 {
        (value * f64::from(self.toolbar) / 44.0).round() as i32
    }
}

impl Default for FrameMetrics {
    fn default() -> Self {
        Self::for_dpi(96)
    }
}

/// Outer selection-window rect for a recorded `region`: the
/// region plus the border ring on every side. The toolbar is a
/// separate window and is not included.
pub fn window_rect(region: Region, m: FrameMetrics) -> Region {
    Region::new(
        region.x - m.border,
        region.y - m.border,
        (region.width as i32 + 2 * m.border) as u32,
        (region.height as i32 + 2 * m.border) as u32,
    )
}

/// Recorded region for an outer selection-window rect (inverse of
/// [`window_rect`]).
pub fn region_from_window(window: Region, m: FrameMetrics) -> Region {
    Region::new(
        window.x + m.border,
        window.y + m.border,
        (window.width as i32 - 2 * m.border).max(0) as u32,
        (window.height as i32 - 2 * m.border).max(0) as u32,
    )
}

/// Which corner/edge a resize handle sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Edge {
    pub const ALL: [Edge; 8] = [
        Edge::TopLeft,
        Edge::Top,
        Edge::TopRight,
        Edge::Right,
        Edge::BottomRight,
        Edge::Bottom,
        Edge::BottomLeft,
        Edge::Left,
    ];
}

/// Handle centres in selection-window client coordinates, in
/// [`Edge::ALL`] order. The region's client origin is
/// `(border, border)`.
pub fn handle_centres(region: Region, m: FrameMetrics) -> [(Edge, (i32, i32)); 8] {
    let (x0, y0) = (m.border, m.border);
    let (x1, y1) = (x0 + region.width as i32, y0 + region.height as i32);
    let (cx, cy) = ((x0 + x1) / 2, (y0 + y1) / 2);
    [
        (Edge::TopLeft, (x0, y0)),
        (Edge::Top, (cx, y0)),
        (Edge::TopRight, (x1, y0)),
        (Edge::Right, (x1, cy)),
        (Edge::BottomRight, (x1, y1)),
        (Edge::Bottom, (cx, y1)),
        (Edge::BottomLeft, (x0, y1)),
        (Edge::Left, (x0, cy)),
    ]
}

fn centred_rect(centre: (i32, i32), size: i32) -> Region {
    Region::new(
        centre.0 - size / 2,
        centre.1 - size / 2,
        size as u32,
        size as u32,
    )
}

/// Drawn handle squares, client coordinates.
pub fn handle_rects(region: Region, m: FrameMetrics) -> [(Edge, Region); 8] {
    handle_centres(region, m).map(|(edge, centre)| (edge, centred_rect(centre, m.handle_drawn())))
}

/// Handle hit targets, client coordinates. Larger than the drawn
/// squares and straddling the border, so they are easy to grab;
/// the parts overlapping the interior are included in the window
/// shape, the rest of the interior stays click-through.
pub fn handle_hit_rects(region: Region, m: FrameMetrics) -> [(Edge, Region); 8] {
    handle_centres(region, m).map(|(edge, centre)| (edge, centred_rect(centre, m.handle_hit())))
}

/// Elapsed/countdown tag pill on the top-left corner, client
/// coordinates. Wide enough for `● 00:07` at the current DPI.
pub fn elapsed_tag_rect(region: Region, m: FrameMetrics) -> Region {
    let _ = region;
    let (w, h) = (m.scaled(92.0), m.scaled(24.0));
    Region::new(
        m.border - m.scaled(10.0),
        m.border - h / 2,
        w as u32,
        h as u32,
    )
}

/// Live size readout pill centred on the bottom edge, client
/// coordinates. Wide enough for `3840 × 2160`.
pub fn size_readout_rect(region: Region, m: FrameMetrics) -> Region {
    let (w, h) = (m.scaled(112.0), m.scaled(24.0));
    let cx = m.border + region.width as i32 / 2;
    let cy = m.border + region.height as i32;
    Region::new(cx - w / 2, cy - h / 2, w as u32, h as u32)
}

fn contains(rect: Region, point: (i32, i32)) -> bool {
    point.0 >= rect.x
        && point.0 < rect.x + rect.width as i32
        && point.1 >= rect.y
        && point.1 < rect.y + rect.height as i32
}

/// Hit-test zones in selection-window client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// Recorded interior. On Windows this area is not part of the
    /// window (except handle/tag overlaps), so the frame never
    /// actually receives these clicks; the zone exists for
    /// geometry completeness/tests.
    Interior,
    /// Resize handle (idle only; locked states report `Border`).
    Handle(Edge),
    /// Border ring / locked handle: drag to move.
    Border,
    /// Elapsed/countdown tag: drag to move.
    Tag,
    /// Size readout pill: drag to move.
    SizeReadout,
}

/// Hit-test a client-coordinate point against the selection
/// geometry. `window` is the outer window rect (only its size is
/// used). Handles win over the border ring; while resize is
/// locked handle areas fall back to move.
pub fn hit_zone(point: (i32, i32), window: Region, m: FrameMetrics, state: FrameState) -> Zone {
    let region = region_from_window(window, m);
    if matches!(
        state,
        FrameState::Recording | FrameState::Paused | FrameState::Countdown
    ) && contains(elapsed_tag_rect(region, m), point)
    {
        return Zone::Tag;
    }
    if state == FrameState::Idle && contains(size_readout_rect(region, m), point) {
        return Zone::SizeReadout;
    }
    if !state.resize_locked() {
        for (edge, rect) in handle_hit_rects(region, m) {
            if contains(rect, point) {
                return Zone::Handle(edge);
            }
        }
    }
    let (x0, y0) = (m.border, m.border);
    let (x1, y1) = (x0 + region.width as i32, y0 + region.height as i32);
    if point.0 >= x0 && point.0 < x1 && point.1 >= y0 && point.1 < y1 {
        // Inside the region: only reachable via the handle/tag
        // overlaps handled above, or locked handle areas.
        if state.resize_locked() {
            for (_, rect) in handle_hit_rects(region, m) {
                if contains(rect, point) {
                    return Zone::Border;
                }
            }
        }
        return Zone::Interior;
    }
    Zone::Border
}

/// Smallest inset from the recorded region's edges (physical
/// px) that is guaranteed to land in [`Zone::Interior`],
/// clearing the handle hit targets and the tag/size-readout
/// pills that overlap the interior edge, plus 1 px of margin
/// for synthetic-click rounding. Derived from the scaled
/// dimensions, so it grows with DPI: at 192 DPI the handle hit
/// target is 52 px and reaches 26 px into the interior, where
/// a fixed 20 px inset would still hit the frame.
pub fn interior_inset(m: FrameMetrics) -> i32 {
    // Handle hit targets are centred on the region corners/edge
    // midpoints; an odd size reaches one px further on the
    // interior side, hence the ceiling half.
    let handle_reach = (m.handle_hit() + 1) / 2;
    // Pills are scaled(24) tall, centred on an edge; the first
    // interior row clear of the pill is just past its inner
    // half.
    let pill_reach = m.scaled(24.0) / 2 + 1;
    handle_reach.max(pill_reach) + 1
}

/// Resize `region` by dragging `edge` by (`dx`, `dy`), honouring
/// [`MIN_REGION`] (the opposite edge stays put). Caller checks
/// [`FrameState::resize_locked`] first.
pub fn resize_region(region: Region, edge: Edge, dx: i32, dy: i32) -> Region {
    let (mut x, mut y) = (region.x, region.y);
    let (mut w, mut h) = (region.width as i32, region.height as i32);
    let (min_w, min_h) = (MIN_REGION.0 as i32, MIN_REGION.1 as i32);
    match edge {
        Edge::Left | Edge::TopLeft | Edge::BottomLeft => {
            let d = dx.min(w - min_w);
            x += d;
            w -= d;
        }
        Edge::Right | Edge::TopRight | Edge::BottomRight => {
            w = (w + dx).max(min_w);
        }
        _ => {}
    }
    match edge {
        Edge::Top | Edge::TopLeft | Edge::TopRight => {
            let d = dy.min(h - min_h);
            y += d;
            h -= d;
        }
        Edge::Bottom | Edge::BottomLeft | Edge::BottomRight => {
            h = (h + dy).max(min_h);
        }
        _ => {}
    }
    Region::new(x, y, w as u32, h as u32)
}

/// [`resize_region`] with the moving edges clamped to `bounds`
/// (the monitor), keeping the anchored edge put.
pub fn resize_region_clamped(
    region: Region,
    edge: Edge,
    dx: i32,
    dy: i32,
    bounds: Region,
) -> Region {
    let resized = resize_region(region, edge, dx, dy);
    let (mut x, mut y) = (resized.x, resized.y);
    let (mut w, mut h) = (resized.width as i32, resized.height as i32);
    let (bx1, by1) = (
        bounds.x + bounds.width as i32,
        bounds.y + bounds.height as i32,
    );
    if x < bounds.x {
        w -= bounds.x - x;
        x = bounds.x;
    }
    if y < bounds.y {
        h -= bounds.y - y;
        y = bounds.y;
    }
    if x + w > bx1 {
        w = bx1 - x;
    }
    if y + h > by1 {
        h = by1 - y;
    }
    Region::new(
        x,
        y,
        w.max(MIN_REGION.0 as i32) as u32,
        h.max(MIN_REGION.1 as i32) as u32,
    )
}

/// Clamp a region into a monitor area: shrink to fit if larger
/// than the area, then move to fit. The region always ends up
/// within one monitor.
pub fn clamp_region(region: Region, bounds: Region) -> Region {
    let w = region.width.min(bounds.width).max(1);
    let h = region.height.min(bounds.height).max(1);
    let x = region
        .x
        .clamp(bounds.x, bounds.x + bounds.width as i32 - w as i32);
    let y = region
        .y
        .clamp(bounds.y, bounds.y + bounds.height as i32 - h as i32);
    Region::new(x, y, w, h)
}

/// Apply a size preset centred on the region's current centre,
/// clamped to the monitor. The returned size is the applied
/// size (smaller than requested only if the monitor is).
pub fn apply_preset(region: Region, preset: (u32, u32), bounds: Region) -> Region {
    let cx = region.x + region.width as i32 / 2;
    let cy = region.y + region.height as i32 / 2;
    clamp_region(
        Region::new(
            cx - preset.0 as i32 / 2,
            cy - preset.1 as i32 / 2,
            preset.0,
            preset.1,
        ),
        bounds,
    )
}

/// Arrow-key nudge, clamped to the monitor.
pub fn nudge_region(region: Region, dx: i32, dy: i32, bounds: Region) -> Region {
    clamp_region(
        Region::new(region.x + dx, region.y + dy, region.width, region.height),
        bounds,
    )
}

/// Region spanned by a drag from `start` to `current` (screen
/// coordinates, any direction), clamped to the monitor. Always
/// at least 1×1 so it can be drawn live during the drag.
pub fn drag_region(start: (i32, i32), current: (i32, i32), bounds: Region) -> Region {
    // Intersect with the monitor rather than clamp-moving, so
    // dragging past an edge pins the selection to that edge.
    let x0 = start
        .0
        .min(current.0)
        .clamp(bounds.x, bounds.x + bounds.width as i32 - 1);
    let y0 = start
        .1
        .min(current.1)
        .clamp(bounds.y, bounds.y + bounds.height as i32 - 1);
    let x1 = start
        .0
        .max(current.0)
        .clamp(x0 + 1, bounds.x + bounds.width as i32);
    let y1 = start
        .1
        .max(current.1)
        .clamp(y0 + 1, bounds.y + bounds.height as i32);
    Region::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
}

/// Finished drag selection, or `None` if it is below
/// [`MIN_REGION`] and should be discarded with a hint.
pub fn finalise_drag_region(
    start: (i32, i32),
    current: (i32, i32),
    bounds: Region,
) -> Option<Region> {
    let region = drag_region(start, current, bounds);
    if region.width >= MIN_REGION.0 && region.height >= MIN_REGION.1 {
        Some(region)
    } else {
        None
    }
}

/// First candidate (topmost first, as enumerated) containing
/// `point`: the window a hover/click would pick.
pub fn pick_window_candidate(point: (i32, i32), candidates: &[Region]) -> Option<usize> {
    candidates.iter().position(|rect| contains(*rect, point))
}

/// Overlap of `region` with `bounds`, or `None` when they do not
/// overlap. Unlike [`clamp_region`] this never moves or grows the
/// region: the part outside `bounds` is simply dropped.
pub fn intersect_region(region: Region, bounds: Region) -> Option<Region> {
    let x0 = region.x.max(bounds.x);
    let y0 = region.y.max(bounds.y);
    let x1 = (region.x + region.width as i32).min(bounds.x + bounds.width as i32);
    let y1 = (region.y + region.height as i32).min(bounds.y + bounds.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Region::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Recording region for a picked window. The window bounds are
/// intersected with the monitor first, so a partially off-screen
/// window records only its visible part instead of being shifted
/// back on-screen whole; the minimum-size policy is applied to
/// that visible part afterwards (expanded centred, clamped to the
/// monitor). A fully visible window at or above the minimum is
/// returned unchanged. `None` when the window does not overlap
/// the monitor at all.
pub fn window_pick_region(window: Region, monitor: Region) -> Option<Region> {
    let visible = intersect_region(window, monitor)?;
    Some(apply_preset(
        visible,
        (
            visible.width.max(MIN_REGION.0),
            visible.height.max(MIN_REGION.1),
        ),
        monitor,
    ))
}

/// Default toolbar position: bottom-centre of the monitor work
/// area, clear of the taskbar edge.
pub fn default_toolbar_position(work: Region, size: (i32, i32), m: FrameMetrics) -> (i32, i32) {
    let margin = m.scaled(24.0);
    clamp_toolbar_position(
        (
            work.x + (work.width as i32 - size.0) / 2,
            work.y + work.height as i32 - size.1 - margin,
        ),
        size,
        work,
    )
}

/// Keep the toolbar fully inside the work area where it fits.
/// On an axis where it does not fit (a wide toolbar at high
/// scaling on a small monitor), centre it on the work area so
/// the spill is split equally on both sides instead of all
/// landing on one neighbour: aligning to the start edge puts
/// more than half the window on the neighbouring monitor once
/// the toolbar is over twice the work area's width, and the
/// OS then treats that neighbour as the window's monitor
/// (rescaling it for that monitor's DPI), which can bounce
/// placement between monitors as the width morphs. Centred,
/// the anchor work area stays fully covered and no single
/// neighbour holds more of the window than the anchor until
/// the toolbar is over three times the work area's width.
pub fn clamp_toolbar_position(pos: (i32, i32), size: (i32, i32), work: Region) -> (i32, i32) {
    let axis = |value: i32, extent: i32, start: i32, span: u32| -> i32 {
        let span = span as i32;
        if extent >= span {
            // Oversized on this axis: centre on the work area,
            // ignoring the requested position, so placement is
            // a fixed point however the size morphs.
            start + (span - extent) / 2
        } else {
            value.clamp(start, start + span - extent)
        }
    };
    (
        axis(pos.0, size.0, work.x, work.width),
        axis(pos.1, size.1, work.y, work.height),
    )
}

/// Row anchor point to adopt/persist for a displayed row in
/// `work`: the point clamped inside the work area. An
/// oversized toolbar is centred on its anchor work area, so
/// its displayed top-left sits outside that area (on a
/// neighbour); adopting or persisting that point verbatim
/// would re-anchor placement to the neighbour on the next
/// sync or launch. The clamped point keeps selecting `work`,
/// and placement re-centres the oversized axis from it.
pub fn toolbar_anchor_point(row_position: (i32, i32), work: Region) -> (i32, i32) {
    (
        row_position.0.clamp(work.x, work.x + work.width as i32 - 1),
        row_position
            .1
            .clamp(work.y, work.y + work.height as i32 - 1),
    )
}

/// Toolbar window height including the optional strips: toast
/// and welcome above the row, custom size entry below it.
pub fn toolbar_window_height(m: FrameMetrics, toast: bool, welcome: bool, custom: bool) -> i32 {
    let mut height = m.toolbar;
    if toast {
        height += m.scaled(38.0);
    }
    if welcome {
        height += m.scaled(66.0);
    }
    if custom {
        height += m.scaled(46.0);
    }
    height
}

/// Height of the strip above the main row (toast + welcome).
pub fn toolbar_top_strip_height(m: FrameMetrics, toast: bool, welcome: bool) -> i32 {
    toolbar_window_height(m, toast, welcome, false) - m.toolbar
}

/// Column boundaries for a strip whose natural design segments
/// (margins, gaps and controls, in 96-DPI units) may be wider
/// than the fitted toolbar window: every segment shrinks by
/// the same factor so the strip ends inside `width` instead of
/// spilling past the window edge (or, for the welcome strip,
/// the right-aligned dismiss button overlapping the checkbox).
/// Boundaries come from cumulative positions, so shrunk
/// controls can never overlap each other.
fn fitted_strip_boundaries(m: FrameMetrics, width: i32, segments: &[f64]) -> Vec<i32> {
    let natural: Vec<i32> = segments.iter().map(|segment| m.scaled(*segment)).collect();
    let total: i32 = natural.iter().sum();
    let fit = if width > 0 && total > width {
        f64::from(width) / f64::from(total)
    } else {
        1.0
    };
    let mut boundaries = Vec::with_capacity(segments.len() + 1);
    let mut cumulative = 0;
    boundaries.push(0);
    for segment in natural {
        cumulative += segment;
        boundaries.push((f64::from(cumulative) * fit).round() as i32);
    }
    boundaries
}

/// Custom-size strip controls (width edit, height edit, Apply,
/// Cancel) in toolbar client coordinates, fitted into the
/// toolbar window `width`: on a narrow fitted toolbar the
/// edits and buttons shrink together instead of running past
/// the window's right edge, where Cancel would be unreachable.
pub fn custom_entry_layout_fitted(m: FrameMetrics, top: i32, width: i32) -> [Region; 4] {
    // margin, edit, "×" gap, edit, gap, Apply, gap, Cancel,
    // margin.
    let bounds = fitted_strip_boundaries(
        m,
        width,
        &[10.0, 72.0, 22.0, 72.0, 12.0, 72.0, 6.0, 72.0, 10.0],
    );
    let y = top + m.scaled(9.0);
    let h = m.scaled(28.0) as u32;
    let rect = |start: usize, end: usize| {
        Region::new(
            bounds[start],
            y,
            (bounds[end] - bounds[start]).max(1) as u32,
            h,
        )
    };
    [rect(1, 2), rect(3, 4), rect(5, 6), rect(7, 8)]
}

/// Welcome strip controls (don't-show-again checkbox, dismiss
/// button) in toolbar client coordinates, fitted into the
/// toolbar window `width`: on a narrow fitted toolbar the
/// checkbox shrinks with the dismiss button instead of the
/// two overlapping.
pub fn welcome_layout_fitted(m: FrameMetrics, toast_h: i32, width: i32) -> (Region, Region) {
    // margin, checkbox, gap, dismiss, margin.
    let bounds = fitted_strip_boundaries(m, width, &[12.0, 190.0, 8.0, 84.0, 12.0]);
    let y = toast_h + m.scaled(36.0);
    if width > bounds[5] {
        // Roomy toolbar: checkbox at its natural size on the
        // left, dismiss right-aligned as before.
        let checkbox = Region::new(
            bounds[1],
            y,
            (bounds[2] - bounds[1]).max(1) as u32,
            m.scaled(24.0) as u32,
        );
        let dismiss = Region::new(
            width - m.scaled(96.0),
            y - m.scaled(2.0),
            m.scaled(84.0) as u32,
            m.scaled(28.0) as u32,
        );
        return (checkbox, dismiss);
    }
    let checkbox = Region::new(
        bounds[1],
        y,
        (bounds[2] - bounds[1]).max(1) as u32,
        m.scaled(24.0) as u32,
    );
    let dismiss = Region::new(
        bounds[3],
        y - m.scaled(2.0),
        (bounds[4] - bounds[3]).max(1) as u32,
        m.scaled(28.0) as u32,
    );
    (checkbox, dismiss)
}

/// Stable toolbar position to persist: the main row's top-left,
/// derived from the window top-left by excluding the temporary
/// strip above the row. The window grows upward while a toast
/// or welcome strip shows so the row stays put; persisting the
/// window top instead would restore the row shifted up by the
/// strip height once the strip is gone.
pub fn toolbar_row_position(
    window_position: (i32, i32),
    m: FrameMetrics,
    toast: bool,
    welcome: bool,
) -> (i32, i32) {
    (
        window_position.0,
        window_position.1 + toolbar_top_strip_height(m, toast, welcome),
    )
}

/// Inverse of [`toolbar_row_position`]: window top-left for a
/// persisted row position, compensating for whatever strip is
/// currently showing above the row.
pub fn toolbar_window_position(
    row_position: (i32, i32),
    m: FrameMetrics,
    toast: bool,
    welcome: bool,
) -> (i32, i32) {
    (
        row_position.0,
        row_position.1 - toolbar_top_strip_height(m, toast, welcome),
    )
}

/// Work area that owns a toolbar row, chosen from the row's
/// top-left anchor alone — never from the window's centre or
/// size. The toolbar morphs between widths (idle, countdown,
/// recording) and rescales on mixed-DPI monitors; selecting by
/// centre lets a width change move the computed centre across a
/// monitor boundary, clamp into the neighbouring work area,
/// and bounce back on the next morph/DPI change. The anchor
/// only moves when the user drags the toolbar (or at launch),
/// so placement for a given row is idempotent. An anchor
/// outside every work area (stale persisted position, removed
/// monitor) falls back to the nearest work area.
pub fn select_toolbar_work_area(row_position: (i32, i32), work_areas: &[Region]) -> Option<Region> {
    let distance_squared = |work: &Region| -> i64 {
        let nearest_x = row_position.0.clamp(work.x, work.x + work.width as i32 - 1);
        let nearest_y = row_position
            .1
            .clamp(work.y, work.y + work.height as i32 - 1);
        let dx = i64::from(row_position.0 - nearest_x);
        let dy = i64::from(row_position.1 - nearest_y);
        dx * dx + dy * dy
    };
    // Containing work area wins (distance 0); ties keep the
    // first, so repeated selection is stable.
    work_areas
        .iter()
        .copied()
        .min_by_key(|work| distance_squared(work))
}

/// Placed toolbar window position for an intended row: window
/// top-left derived from the row, clamped into the work area
/// the row anchor selects. Size changes (state morphs, DPI
/// rescale) re-clamp within that same work area instead of
/// re-selecting a monitor, so they cannot bounce the toolbar
/// between mixed-DPI monitors. A toolbar wider than the work
/// area is centred on it (see [`clamp_toolbar_position`]), so
/// even at over twice the work area's width the anchor keeps
/// the largest share of the window; callers that track the
/// anchor work area explicitly (rather than re-deriving it
/// from the row) keep that anchor across morphs regardless.
pub fn place_toolbar(
    row_position: (i32, i32),
    m: FrameMetrics,
    toast: bool,
    welcome: bool,
    size: (i32, i32),
    work_areas: &[Region],
) -> Option<(i32, i32)> {
    let work = select_toolbar_work_area(row_position, work_areas)?;
    Some(clamp_toolbar_position(
        toolbar_window_position(row_position, m, toast, welcome),
        size,
        work,
    ))
}

/// Toolbar controls, left to right per state. Display-only
/// controls (`Elapsed`, `SizeEstimate`, `Progress`, `Countdown`)
/// are not clickable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarControl {
    Drag,
    Mode,
    Preset,
    Record,
    Fps,
    Quality,
    Cursor,
    Delay,
    Gear,
    Close,
    Stop,
    Pause,
    Resume,
    Cancel,
    Elapsed,
    SizeEstimate,
    Progress,
    Countdown,
}

impl ToolbarControl {
    pub fn is_clickable(self) -> bool {
        !matches!(
            self,
            ToolbarControl::Elapsed
                | ToolbarControl::SizeEstimate
                | ToolbarControl::Progress
                | ToolbarControl::Countdown
        )
    }

    /// Accessible name / tooltip base text.
    pub fn tooltip(self) -> &'static str {
        match self {
            ToolbarControl::Drag => "Drag to move the toolbar",
            ToolbarControl::Mode => "Capture mode: region, window or full screen",
            ToolbarControl::Preset => "Recording size preset",
            ToolbarControl::Record => "Record (R)",
            ToolbarControl::Fps => "Frames per second",
            ToolbarControl::Quality => "Quality",
            ToolbarControl::Cursor => "Show the cursor in the recording",
            ToolbarControl::Delay => "Delayed start",
            ToolbarControl::Gear => "Settings and help",
            ToolbarControl::Close => "Close CropLoop",
            ToolbarControl::Stop => "Stop and save (S)",
            ToolbarControl::Pause => "Pause (P)",
            ToolbarControl::Resume => "Resume (P)",
            ToolbarControl::Cancel => "Cancel",
            ToolbarControl::Elapsed => "Elapsed recording time",
            ToolbarControl::SizeEstimate => "Approximate file size so far",
            ToolbarControl::Progress => "Encoding progress",
            ToolbarControl::Countdown => "Recording starts after the countdown; Esc cancels",
        }
    }
}

/// Display values the app pushes into the toolbar/rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ToolbarDisplay {
    pub elapsed_secs: u64,
    pub size_estimate: Option<(u64, u64)>,
    pub countdown_secs: Option<u32>,
    /// 0.0–1.0, or `None` for indeterminate encoding progress.
    pub encoding_progress: Option<f32>,
}

/// One toolbar element in toolbar-row client coordinates
/// (origin at the main row's top-left).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolbarItem {
    pub control: ToolbarControl,
    pub rect: Region,
    pub label: String,
    pub tooltip: String,
    pub enabled: bool,
}

/// Computed single-row toolbar layout.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolbarLayout {
    pub width: i32,
    pub height: i32,
    pub items: Vec<ToolbarItem>,
    /// X positions of group separators between items.
    pub separators: Vec<i32>,
}

impl ToolbarLayout {
    pub fn item(&self, control: ToolbarControl) -> Option<&ToolbarItem> {
        self.items.iter().find(|item| item.control == control)
    }

    /// Control at a row client-coordinate point, if any.
    pub fn control_at(&self, point: (i32, i32)) -> Option<ToolbarControl> {
        self.items
            .iter()
            .find(|item| contains(item.rect, point))
            .map(|item| item.control)
    }
}

/// Toolbar layout for a state. Idle is the full quick-settings
/// row; recording/paused/countdown/encoding morph to transport
/// only. Widths are fixed per control at the current DPI (labels
/// are drawn centred and ellipsised if a translation outgrows
/// them); the drag handle is present in every state so the
/// toolbar can always be moved out of the way.
pub fn toolbar_layout(
    state: ToolbarState,
    settings: &ToolbarSettings,
    region: Region,
    display: &ToolbarDisplay,
    m: FrameMetrics,
) -> ToolbarLayout {
    toolbar_layout_fitted(state, settings, region, display, m, None)
}

/// [`toolbar_layout`] fitted into `max_width` physical pixels
/// (the anchor monitor's work-area width). When the natural
/// row is wider than the work area — a small monitor at high
/// scaling — every control, gap and pad shrinks by the same
/// factor so the whole row, Mode included, stays on that
/// monitor and clickable instead of spilling off both sides
/// when centred. Labels ellipsise in the narrower controls;
/// tooltips still name every control. A `max_width` at or
/// above the natural width (or `None`) gives the natural
/// layout unchanged.
pub fn toolbar_layout_fitted(
    state: ToolbarState,
    settings: &ToolbarSettings,
    region: Region,
    display: &ToolbarDisplay,
    m: FrameMetrics,
    max_width: Option<i32>,
) -> ToolbarLayout {
    use ToolbarControl as C;
    let settings = settings.normalised();
    let pad = m.scaled(6.0);
    let gap = m.scaled(2.0);
    let group_gap = m.scaled(10.0);
    let item_y = m.scaled(5.0);
    let item_h = m.toolbar - 2 * item_y;

    // (control, design width, label, tooltip override, group break before)
    let mut spec: Vec<(ToolbarControl, f64, String, Option<String>, bool)> = Vec::new();
    let mut push = |control, width, label: String, tooltip: Option<String>, group: bool| {
        spec.push((control, width, label, tooltip, group));
    };
    push(C::Drag, 22.0, String::new(), None, false);
    match state {
        ToolbarState::Idle => {
            push(
                C::Mode,
                104.0,
                format!("{} ▾", settings.mode.label()),
                None,
                true,
            );
            let preset_tooltip = match settings.mode {
                CaptureMode::FullScreen => fullscreen_warning(region)
                    .map(str::to_string)
                    .or_else(|| Some(C::Preset.tooltip().to_string())),
                _ => None,
            };
            push(
                C::Preset,
                112.0,
                format!("{}×{} ▾", region.width, region.height),
                preset_tooltip,
                false,
            );
            push(C::Record, 96.0, "● Record".to_string(), None, true);
            push(C::Fps, 76.0, format!("{} fps ▾", settings.fps), None, true);
            push(
                C::Quality,
                104.0,
                format!("{} ▾", settings.quality.label()),
                quality_warning(settings.quality, region).map(str::to_string),
                false,
            );
            push(
                C::Cursor,
                42.0,
                String::new(),
                Some(format!(
                    "Show the cursor in the recording: {}",
                    if settings.cursor { "on" } else { "off" }
                )),
                false,
            );
            push(
                C::Delay,
                76.0,
                format!("◷ {} ▾", delay_menu_label(settings.delay_secs)),
                None,
                false,
            );
            push(C::Gear, 42.0, "⚙".to_string(), None, true);
            push(C::Close, 42.0, "✕".to_string(), None, false);
        }
        ToolbarState::Countdown => {
            let secs = display.countdown_secs.unwrap_or(settings.delay_secs);
            push(C::Cancel, 96.0, "✕ Cancel".to_string(), None, true);
            push(
                C::Countdown,
                168.0,
                format!("Recording in {secs}…"),
                None,
                false,
            );
        }
        ToolbarState::Recording => {
            push(C::Stop, 92.0, "■ Stop".to_string(), None, true);
            push(C::Pause, 96.0, "❚❚ Pause".to_string(), None, false);
            push(
                C::Elapsed,
                84.0,
                format_elapsed(display.elapsed_secs),
                None,
                true,
            );
            push(
                C::SizeEstimate,
                132.0,
                display
                    .size_estimate
                    .map(|(low, high)| format_size_estimate_range(low, high))
                    .unwrap_or_else(|| "~—".to_string()),
                None,
                false,
            );
        }
        ToolbarState::Paused => {
            push(C::Resume, 104.0, "▶ Resume".to_string(), None, true);
            push(C::Stop, 92.0, "■ Stop".to_string(), None, false);
            push(
                C::Elapsed,
                84.0,
                format_elapsed(display.elapsed_secs),
                None,
                true,
            );
        }
        ToolbarState::Encoding => {
            let label = match display.encoding_progress {
                Some(progress) => {
                    format!(
                        "Encoding… {}%",
                        (progress.clamp(0.0, 1.0) * 100.0).round() as u32
                    )
                }
                None => "Encoding…".to_string(),
            };
            push(C::Progress, 240.0, label, None, true);
            push(C::Cancel, 96.0, "✕ Cancel".to_string(), None, false);
        }
    }

    // Natural width first, so an oversized row can shrink
    // uniformly to fit the work area (see above). The factor
    // applies to pads/gaps as well as controls, and the last
    // control absorbs rounding so the fitted width never
    // exceeds `max_width`.
    let natural: i32 = 2 * pad
        + spec
            .iter()
            .enumerate()
            .map(|(index, (_, width, _, _, group))| {
                let spacing = if index == 0 {
                    0
                } else if *group {
                    group_gap
                } else {
                    gap
                };
                spacing + m.scaled(*width)
            })
            .sum::<i32>();
    let fit = match max_width {
        Some(max) if max > 0 && natural > max => max as f64 / natural as f64,
        _ => 1.0,
    };
    let shrink = |value: i32| -> i32 {
        if fit >= 1.0 {
            value
        } else {
            ((value as f64 * fit).round() as i32).max(1)
        }
    };
    let pad = shrink(pad);
    let gap = shrink(gap);
    let group_gap = shrink(group_gap);

    let mut items = Vec::new();
    let mut separators = Vec::new();
    let mut x = pad;
    let count = spec.len();
    for (index, (control, width, label, tooltip, group)) in spec.into_iter().enumerate() {
        if group && !items.is_empty() {
            separators.push(x + group_gap / 2 - gap);
            x += group_gap;
        } else if !items.is_empty() {
            x += gap;
        }
        let mut w = shrink(m.scaled(width));
        if fit < 1.0 && index + 1 == count {
            // Absorb rounding in the last control so the row
            // ends exactly at (never past) the fitted width.
            if let Some(max) = max_width {
                w = (max - pad - x).max(1);
            }
        }
        items.push(ToolbarItem {
            control,
            rect: Region::new(x, item_y, w as u32, item_h as u32),
            label,
            tooltip: tooltip.unwrap_or_else(|| control.tooltip().to_string()),
            enabled: control.is_clickable(),
        });
        x += w;
    }
    ToolbarLayout {
        width: x + pad,
        height: m.toolbar,
        items,
        separators,
    }
}

/// Frame creation options. `FrameConfig::default()` preserves
/// the pre-beta.3 behaviour (restored 800×450 region, no welcome
/// prompt); the app opts into startup drag-select and the welcome
/// prompt from its persisted settings.
#[derive(Debug, Clone, Copy)]
pub struct FrameConfig {
    /// Initial / restored recording region. Clamped to its
    /// monitor on creation.
    pub region: Region,
    pub state: FrameState,
    /// Persisted quick settings to seed the toolbar with.
    pub settings: ToolbarSettings,
    /// `true` when `region` is a restored previous selection:
    /// show the rectangle straight away. `false` starts in the
    /// dimmed drag-select overlay (Esc then emits `Close`).
    pub restored_region: bool,
    /// Show the one-time welcome prompt above the toolbar.
    pub show_welcome: bool,
    /// Remembered toolbar main-row top-left (physical px,
    /// excluding any strip above the row — see
    /// [`FrameEvent::toolbar_position`]), or `None` for
    /// bottom-centre of the region's monitor. Restore
    /// compensates for the strip currently showing, so the row
    /// lands where it was left.
    pub toolbar_position: Option<(i32, i32)>,
}

impl Default for FrameConfig {
    fn default() -> Self {
        Self {
            region: Region::new(200, 200, 800, 450),
            state: FrameState::Idle,
            settings: ToolbarSettings::default(),
            restored_region: true,
            show_welcome: false,
            toolbar_position: None,
        }
    }
}

/// Frame errors.
#[derive(Debug)]
pub enum FrameError {
    /// No frame implementation on this platform yet.
    Unsupported,
    /// OS window creation/manipulation failed.
    Os(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Unsupported => write!(f, "native frame not implemented on this platform"),
            FrameError::Os(msg) => write!(f, "frame OS error: {msg}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Callback receiving frame intents. Called on the frame thread;
/// it may use a [`FrameHandle`] (posting is thread-safe) but must
/// not block the frame thread for long.
pub type FrameCallback = Box<dyn FnMut(FrameEvent)>;

#[cfg(not(windows))]
mod stub {
    use super::*;

    /// Non-Windows stub handle: same API as the Windows
    /// `FrameHandle`, every method a no-op.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct FrameHandle;

    impl FrameHandle {
        pub fn show(&self) {}
        pub fn set_state(&self, _state: FrameState) {}
        pub fn set_toolbar_state(&self, _state: ToolbarState) {}
        pub fn set_region(&self, _region: Region) {}
        pub fn set_region_size(&self, _width: u32, _height: u32) {}
        pub fn set_toolbar_settings(&self, _settings: ToolbarSettings) {}
        pub fn set_elapsed(&self, _elapsed_secs: u64) {}
        pub fn set_size_estimate(&self, _bytes: Option<(u64, u64)>) {}
        pub fn set_encoding_progress(&self, _progress: Option<f32>) {}
        pub fn show_toast(&self, _message: &str) {}
        pub fn set_welcome_prompt(&self, _show: bool) {}
        pub fn set_selection_visible(&self, _visible: bool) {}
        pub fn start_drag_select(&self) {}
        pub fn close(&self) {}
    }

    /// Non-Windows stub: same API, always
    /// [`FrameError::Unsupported`] until the macOS/Wayland/X11
    /// milestones.
    pub struct FrameWindow {
        region: Region,
        state: FrameState,
        settings: ToolbarSettings,
    }

    impl FrameWindow {
        pub fn new(config: FrameConfig, _callback: FrameCallback) -> Result<Self, FrameError> {
            Err(FrameError::Unsupported).map(|()| Self {
                region: config.region,
                state: config.state,
                settings: config.settings.normalised(),
            })
        }
        pub fn show(&self) {}
        /// Cross-thread handle; no-ops on this platform.
        pub fn handle(&self) -> FrameHandle {
            FrameHandle
        }
        pub fn region(&self) -> Region {
            self.region
        }
        pub fn state(&self) -> FrameState {
            self.state
        }
        pub fn toolbar_state(&self) -> ToolbarState {
            self.state.into()
        }
        pub fn settings(&self) -> ToolbarSettings {
            self.settings
        }
        pub fn set_region(&mut self, region: Region) {
            self.region = region;
        }
        pub fn set_state(&mut self, state: FrameState) {
            self.state = state;
        }
        pub fn set_toolbar_state(&mut self, state: ToolbarState) {
            self.state = state.into();
        }
        pub fn set_toolbar_settings(&mut self, settings: ToolbarSettings) {
            self.settings = settings.normalised();
        }
        pub fn show_toast(&mut self, _message: &str) {}
        pub fn set_welcome_prompt(&mut self, _show: bool) {}
        pub fn start_drag_select(&mut self) {}
        pub fn close(&mut self) {}
        /// Raw OS window handle (HWND as isize on Windows), 0 here.
        pub fn raw_handle(&self) -> isize {
            0
        }
        pub fn toolbar_raw_handle(&self) -> isize {
            0
        }
        pub fn overlay_raw_handle(&self) -> isize {
            0
        }
        pub fn poll_countdown(&mut self) {}
        pub fn run_message_loop(&mut self) {}
    }
}

#[cfg(not(windows))]
pub use stub::{FrameHandle, FrameWindow};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_rect_round_trips() {
        let m = FrameMetrics::default();
        let region = Region::new(214, 214, 484, 384);
        let window = window_rect(region, m);
        assert_eq!(window, Region::new(200, 200, 512, 412));
        assert_eq!(region_from_window(window, m), region);
    }

    #[test]
    fn metrics_scale_with_dpi() {
        assert_eq!(
            FrameMetrics::for_dpi(96),
            FrameMetrics {
                border: 14,
                toolbar: 44
            }
        );
        assert_eq!(
            FrameMetrics::for_dpi(192),
            FrameMetrics {
                border: 28,
                toolbar: 88
            }
        );
        // Hit targets are larger than drawn handles at any DPI.
        for dpi in [96, 120, 144, 192] {
            let m = FrameMetrics::for_dpi(dpi);
            assert!(m.handle_hit() > m.handle_drawn(), "dpi {dpi}");
        }
    }

    #[test]
    fn hit_zones_handles_border_interior() {
        let m = FrameMetrics::default();
        let region = Region::new(214, 214, 800, 450);
        let window = window_rect(region, m);
        // Interior centre (client coords) is click-through.
        assert_eq!(
            hit_zone((414, 239), window, m, FrameState::Idle),
            Zone::Interior
        );
        // Corners and edge midpoints are handles.
        assert_eq!(
            hit_zone((14, 14), window, m, FrameState::Idle),
            Zone::Handle(Edge::TopLeft)
        );
        assert_eq!(
            hit_zone((414, 14), window, m, FrameState::Idle),
            Zone::Handle(Edge::Top)
        );
        assert_eq!(
            hit_zone((814, 464), window, m, FrameState::Idle),
            Zone::Handle(Edge::BottomRight)
        );
        // Hit target extends beyond the drawn square.
        let drawn = handle_rects(region, m)[0].1;
        assert_eq!(
            hit_zone((drawn.x - 4, drawn.y - 4), window, m, FrameState::Idle),
            Zone::Handle(Edge::TopLeft)
        );
        // Border ring between handles moves.
        assert_eq!(
            hit_zone((200, 7), window, m, FrameState::Idle),
            Zone::Border
        );
        assert_eq!(
            hit_zone((7, 200), window, m, FrameState::Idle),
            Zone::Border
        );
        // Size readout pill on the bottom edge while idle.
        let readout = size_readout_rect(region, m);
        assert_eq!(
            hit_zone((readout.x + 4, readout.y + 4), window, m, FrameState::Idle),
            Zone::SizeReadout
        );
        // Recording: handles locked to move, tag appears (the tag
        // covers the top-left corner and also drags to move).
        assert_eq!(
            hit_zone((814, 464), window, m, FrameState::Recording),
            Zone::Border
        );
        let tag = elapsed_tag_rect(region, m);
        assert_eq!(
            hit_zone((tag.x + 4, tag.y + 4), window, m, FrameState::Recording),
            Zone::Tag
        );
        assert_eq!(
            hit_zone((tag.x + 4, tag.y + 4), window, m, FrameState::Paused),
            Zone::Tag
        );
        // Interior stays click-through while recording.
        assert_eq!(
            hit_zone((414, 239), window, m, FrameState::Recording),
            Zone::Interior
        );
    }

    #[test]
    fn resize_honours_min_anchor_and_clamp() {
        let r = Region::new(100, 100, 800, 450);
        assert_eq!(
            resize_region(r, Edge::Right, 50, 0),
            Region::new(100, 100, 850, 450)
        );
        assert_eq!(
            resize_region(r, Edge::Left, 50, 0),
            Region::new(150, 100, 750, 450)
        );
        assert_eq!(
            resize_region(r, Edge::Right, -10_000, 0).width,
            MIN_REGION.0
        );
        assert_eq!(
            resize_region(r, Edge::Top, 0, 10_000),
            Region::new(100, 100 + 450 - MIN_REGION.1 as i32, 800, MIN_REGION.1)
        );
        assert_eq!(
            resize_region(r, Edge::BottomRight, 10, 20),
            Region::new(100, 100, 810, 470)
        );
        // Clamped resize keeps the anchored edge and stays on the
        // monitor.
        let monitor = Region::new(0, 0, 1000, 800);
        assert_eq!(
            resize_region_clamped(r, Edge::Right, 10_000, 0, monitor),
            Region::new(100, 100, 900, 450)
        );
        assert_eq!(
            resize_region_clamped(r, Edge::Left, -10_000, 0, monitor),
            Region::new(0, 100, 900, 450)
        );
    }

    #[test]
    fn clamp_preset_centred_and_nudge() {
        let work = Region::new(0, 0, 1920, 1040);
        assert_eq!(
            clamp_region(Region::new(1800, 900, 800, 450), work),
            Region::new(1120, 590, 800, 450)
        );
        assert_eq!(
            clamp_region(Region::new(-50, -50, 4000, 2000), work),
            Region::new(0, 0, 1920, 1040)
        );
        // Preset centres on the current region.
        assert_eq!(
            apply_preset(Region::new(100, 100, 800, 450), (640, 360), work),
            Region::new(180, 145, 640, 360)
        );
        // …and clamps at the monitor edge, reporting applied size.
        assert_eq!(
            apply_preset(Region::new(1700, 900, 200, 100), (1280, 720), work),
            Region::new(640, 320, 1280, 720)
        );
        assert_eq!(
            nudge_region(Region::new(0, 0, 800, 450), -10, 5, work),
            Region::new(0, 5, 800, 450)
        );
        assert_eq!(
            nudge_region(Region::new(100, 100, 800, 450), 1, -1, work),
            Region::new(101, 99, 800, 450)
        );
    }

    #[test]
    fn drag_select_geometry() {
        let monitor = Region::new(0, 0, 1920, 1080);
        // Any drag direction normalises.
        assert_eq!(
            drag_region((900, 600), (100, 100), monitor),
            Region::new(100, 100, 800, 500)
        );
        assert_eq!(
            finalise_drag_region((100, 100), (900, 600), monitor),
            Some(Region::new(100, 100, 800, 500))
        );
        // Below minimum is discarded.
        assert_eq!(finalise_drag_region((100, 100), (200, 150), monitor), None);
        // Dragging past the monitor edge clamps to it.
        assert_eq!(
            drag_region((1800, 900), (3000, 2000), monitor),
            Region::new(1800, 900, 120, 180)
        );
        // Secondary monitor with negative origin.
        let left = Region::new(-1920, 0, 1920, 1080);
        assert_eq!(
            finalise_drag_region((-1000, 100), (-200, 550), left),
            Some(Region::new(-1000, 100, 800, 450))
        );
    }

    #[test]
    fn window_candidate_picking_is_topmost_first() {
        let candidates = [
            Region::new(0, 0, 400, 300),
            Region::new(100, 100, 800, 600),
            Region::new(1000, 100, 400, 300),
        ];
        assert_eq!(pick_window_candidate((150, 150), &candidates), Some(0));
        assert_eq!(pick_window_candidate((500, 400), &candidates), Some(1));
        assert_eq!(pick_window_candidate((1200, 200), &candidates), Some(2));
        assert_eq!(pick_window_candidate((900, 900), &candidates), None);
        // Right/bottom edges are exclusive.
        assert_eq!(pick_window_candidate((400, 150), &candidates), Some(1));
    }

    #[test]
    fn window_pick_intersects_offscreen_bounds_before_min_size() {
        let monitor = Region::new(0, 0, 1920, 1080);
        // Fully visible and above the minimum: unchanged, odd
        // sizes included.
        assert_eq!(
            window_pick_region(Region::new(100, 100, 801, 601), monitor),
            Some(Region::new(100, 100, 801, 601))
        );
        // Fully visible but below the minimum: expanded centred
        // to the minimum, as before.
        assert_eq!(
            window_pick_region(Region::new(100, 100, 80, 40), monitor),
            Some(Region::new(60, 75, 160, 90))
        );
        // Partially off-screen top-left: only the visible part
        // is picked, not the whole window shifted back on-screen.
        assert_eq!(
            window_pick_region(Region::new(-200, -100, 800, 600), monitor),
            Some(Region::new(0, 0, 600, 500))
        );
        // Partially off-screen bottom-right with a visible sliver
        // below the minimum: the minimum is applied to the
        // visible part, then clamped inside the monitor.
        assert_eq!(
            window_pick_region(Region::new(1900, 1050, 800, 600), monitor),
            Some(Region::new(1760, 990, 160, 90))
        );
        // No overlap with the monitor at all.
        assert_eq!(
            window_pick_region(Region::new(-900, 100, 800, 600), monitor),
            None
        );
        assert_eq!(
            intersect_region(Region::new(100, 100, 800, 600), monitor),
            Some(Region::new(100, 100, 800, 600))
        );
    }

    #[test]
    fn state_transitions_and_resize_lock() {
        use FrameIntent as I;
        use FrameState as S;
        assert_eq!(transition(S::Idle, I::Record), Some(S::Recording));
        assert_eq!(transition(S::Recording, I::Pause), Some(S::Paused));
        assert_eq!(transition(S::Paused, I::Resume), Some(S::Recording));
        assert_eq!(transition(S::Paused, I::Stop), Some(S::Idle));
        assert_eq!(transition(S::Recording, I::Cancel), Some(S::Idle));
        assert_eq!(transition(S::Countdown, I::Cancel), Some(S::Idle));
        assert_eq!(transition(S::Encoding, I::Cancel), Some(S::Idle));
        assert_eq!(transition(S::Idle, I::Pause), None);
        assert_eq!(transition(S::Idle, I::Stop), None);
        assert_eq!(transition(S::Recording, I::Record), None);
        assert_eq!(transition(S::Encoding, I::Record), None);
        // Quick settings lock while a take is in progress.
        assert_eq!(transition(S::Idle, I::FpsChanged(20)), Some(S::Idle));
        assert_eq!(transition(S::Recording, I::FpsChanged(20)), None);
        assert_eq!(
            transition(S::Paused, I::ModeChanged(CaptureMode::Window)),
            None
        );
        assert_eq!(
            transition(
                S::Idle,
                I::PresetChanged {
                    width: 640,
                    height: 360
                }
            ),
            Some(S::Idle)
        );
        // Moving (RegionChanged) stays available while recording.
        assert_eq!(
            transition(S::Recording, I::RegionChanged),
            Some(S::Recording)
        );
        assert!(!S::Idle.resize_locked());
        for state in [S::Countdown, S::Recording, S::Paused, S::Encoding] {
            assert!(state.resize_locked(), "{state:?}");
        }
        // Toolbar/frame state conversions round-trip.
        for state in [S::Idle, S::Countdown, S::Recording, S::Paused, S::Encoding] {
            assert_eq!(FrameState::from(ToolbarState::from(state)), state);
        }
    }

    #[test]
    fn toolbar_layout_morphs() {
        use ToolbarControl as C;
        let m = FrameMetrics::default();
        let settings = ToolbarSettings::default();
        let region = Region::new(0, 0, 1280, 720);
        let display = ToolbarDisplay {
            elapsed_secs: 7,
            size_estimate: Some((1_200_000, 2_400_000)),
            countdown_secs: Some(3),
            encoding_progress: Some(0.42),
        };
        let controls = |state| {
            toolbar_layout(state, &settings, region, &display, m)
                .items
                .iter()
                .map(|item| item.control)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            controls(ToolbarState::Idle),
            [
                C::Drag,
                C::Mode,
                C::Preset,
                C::Record,
                C::Fps,
                C::Quality,
                C::Cursor,
                C::Delay,
                C::Gear,
                C::Close
            ]
        );
        assert_eq!(
            controls(ToolbarState::Recording),
            [C::Drag, C::Stop, C::Pause, C::Elapsed, C::SizeEstimate]
        );
        assert_eq!(
            controls(ToolbarState::Paused),
            [C::Drag, C::Resume, C::Stop, C::Elapsed]
        );
        assert_eq!(
            controls(ToolbarState::Countdown),
            [C::Drag, C::Cancel, C::Countdown]
        );
        assert_eq!(
            controls(ToolbarState::Encoding),
            [C::Drag, C::Progress, C::Cancel]
        );

        // Labels reflect settings/display; items never overlap and
        // stay inside the layout width.
        let idle = toolbar_layout(ToolbarState::Idle, &settings, region, &display, m);
        assert_eq!(idle.item(C::Preset).unwrap().label, "1280×720 ▾");
        assert_eq!(idle.item(C::Fps).unwrap().label, "10 fps ▾");
        assert_eq!(idle.item(C::Mode).unwrap().label, "Region ▾");
        for state in [
            ToolbarState::Idle,
            ToolbarState::Countdown,
            ToolbarState::Recording,
            ToolbarState::Paused,
            ToolbarState::Encoding,
        ] {
            let layout = toolbar_layout(state, &settings, region, &display, m);
            let mut previous_end = 0;
            for item in &layout.items {
                assert!(item.rect.x >= previous_end, "{state:?} overlap");
                assert!(item.rect.x + item.rect.width as i32 <= layout.width);
                assert!(!item.tooltip.is_empty());
                previous_end = item.rect.x + item.rect.width as i32;
            }
            assert_eq!(layout.height, m.toolbar);
        }
        let recording = toolbar_layout(ToolbarState::Recording, &settings, region, &display, m);
        assert_eq!(recording.item(C::Elapsed).unwrap().label, "00:07");
        assert_eq!(
            recording.item(C::SizeEstimate).unwrap().label,
            "~1.2–2.4 MB"
        );
        assert!(!recording.item(C::Elapsed).unwrap().enabled);
        let encoding = toolbar_layout(ToolbarState::Encoding, &settings, region, &display, m);
        assert_eq!(encoding.item(C::Progress).unwrap().label, "Encoding… 42%");
        // Every control has a tooltip/accessible name.
        for control in [
            C::Drag,
            C::Mode,
            C::Preset,
            C::Record,
            C::Fps,
            C::Quality,
            C::Cursor,
            C::Delay,
            C::Gear,
            C::Close,
            C::Stop,
            C::Pause,
            C::Resume,
            C::Cancel,
            C::Elapsed,
            C::SizeEstimate,
            C::Progress,
            C::Countdown,
        ] {
            assert!(!control.tooltip().is_empty(), "{control:?}");
        }
    }

    #[test]
    fn menu_warnings_and_labels() {
        assert_eq!(preset_menu_label((640, 360)), "640 × 360");
        assert_eq!(preset_menu_label((1280, 720)), "1280 × 720 — large files");
        assert_eq!(
            preset_menu_label((1920, 1080)),
            "1920 × 1080 — very large files"
        );
        let big = Region::new(0, 0, 1920, 1080);
        let small = Region::new(0, 0, 640, 360);
        assert_eq!(
            quality_menu_label(QualityChoice::Small, big),
            "Small — full size, less smooth"
        );
        assert_eq!(quality_menu_label(QualityChoice::Balanced, big), "Balanced");
        assert_eq!(
            quality_menu_label(QualityChoice::Sharp, big),
            "Sharp — very large files at this size"
        );
        assert_eq!(
            quality_menu_label(QualityChoice::Sharp, small),
            "Sharp — larger files"
        );
        assert!(fullscreen_warning(big).is_some());
        assert!(fullscreen_warning(Region::new(0, 0, 3840, 2160)).is_some());
        assert_eq!(fullscreen_warning(small), None);
        assert_eq!(delay_menu_label(0), "Off");
        assert_eq!(delay_menu_label(3), "3 s");
        // Frame rates: no warning at the everyday rates, a
        // large-file warning at 24/30 (beta.4), escalating.
        assert_eq!(fps_menu_label(5), "5 fps");
        assert_eq!(fps_menu_label(10), "10 fps");
        assert_eq!(fps_menu_label(15), "15 fps");
        assert_eq!(fps_menu_label(20), "20 fps — larger files");
        assert_eq!(fps_menu_label(24), "24 fps — large files");
        assert_eq!(fps_menu_label(30), "30 fps — very large files");
        assert_eq!(FPS_OPTIONS, [5, 10, 12, 15, 20, 24, 30]);
        assert_eq!(ToolbarSettings::default().fps, 10);
    }

    #[test]
    fn formatting_and_normalisation() {
        assert_eq!(format_elapsed(0), "00:00");
        assert_eq!(format_elapsed(7), "00:07");
        assert_eq!(format_elapsed(65), "01:05");
        assert_eq!(format_elapsed(3723), "1:02:03");
        assert_eq!(format_size_estimate(500), "~500 B");
        assert_eq!(format_size_estimate(12_400), "~12 KB");
        assert_eq!(format_size_estimate(1_800_000), "~1.8 MB");
        assert_eq!(
            format_size_estimate_range(1_200_000, 2_400_000),
            "~1.2–2.4 MB"
        );
        assert_eq!(format_size_estimate_range(24_000, 12_000), "~12–24 KB");
        assert_eq!(
            format_size_readout(Region::new(0, 0, 1280, 720)),
            "1280 × 720"
        );
        assert_eq!(normalise_fps(12), 12);
        assert_eq!(normalise_fps(24), 24);
        assert_eq!(normalise_fps(30), 30);
        // 30 is the cap: anything above (or unlisted) falls
        // back to the 10 fps default.
        assert_eq!(normalise_fps(31), 10);
        assert_eq!(normalise_fps(60), 10);
        assert_eq!(normalise_delay(5), 5);
        assert_eq!(normalise_delay(4), 0);
        assert_eq!(countdown_tick(3), CountdownTick::Remaining(2));
        assert_eq!(countdown_tick(1), CountdownTick::Start);
        assert_eq!(countdown_tick(0), CountdownTick::Start);
        let settings = ToolbarSettings {
            fps: 99,
            delay_secs: 99,
            ..ToolbarSettings::default()
        }
        .normalised();
        assert_eq!((settings.fps, settings.delay_secs), (10, 0));
    }

    #[test]
    fn toolbar_placement_and_strips() {
        let m = FrameMetrics::default();
        let work = Region::new(0, 0, 1920, 1040);
        let size = (720, m.toolbar);
        let (x, y) = default_toolbar_position(work, size, m);
        assert_eq!(x, (1920 - 720) / 2);
        assert_eq!(y, 1040 - m.toolbar - 24);
        assert_eq!(
            clamp_toolbar_position((-50, 5000), size, work),
            (0, 1040 - m.toolbar)
        );
        assert_eq!(toolbar_window_height(m, false, false, false), m.toolbar);
        assert!(toolbar_window_height(m, true, true, true) > m.toolbar);
        assert_eq!(toolbar_top_strip_height(m, true, false), m.scaled(38.0));
    }

    #[test]
    fn countdown_uninterrupted_starts_exactly_once() {
        let mut timer = CountdownTimer::new();
        assert!(!timer.is_active());
        timer.start(3);
        assert_eq!(timer.remaining(), Some(3));
        assert_eq!(
            timer.tick(FrameState::Countdown),
            Some(CountdownTick::Remaining(2))
        );
        assert_eq!(
            timer.tick(FrameState::Countdown),
            Some(CountdownTick::Remaining(1))
        );
        assert_eq!(
            timer.tick(FrameState::Countdown),
            Some(CountdownTick::Start)
        );
        assert!(!timer.is_active());
        // A duplicate/late tick after Start must not emit Record
        // a second time, whatever state the frame has moved to.
        assert_eq!(timer.tick(FrameState::Countdown), None);
        assert_eq!(timer.tick(FrameState::Recording), None);
    }

    #[test]
    fn countdown_cancel_invalidates_late_tick() {
        let mut timer = CountdownTimer::new();
        timer.start(1);
        timer.cancel();
        assert_eq!(timer.remaining(), None);
        // Late timer tick after cancel: no Record, in the
        // settled Idle state or if it somehow still reads
        // Countdown.
        assert_eq!(timer.tick(FrameState::Idle), None);
        assert_eq!(timer.tick(FrameState::Countdown), None);
        // A new countdown started straight after the cancel is
        // unaffected and still starts.
        timer.start(1);
        assert_eq!(
            timer.tick(FrameState::Countdown),
            Some(CountdownTick::Start)
        );
    }

    #[test]
    fn countdown_superseded_by_encoding_invalidates_late_tick() {
        // Encoding pushed during the countdown (apply_state
        // cancels the timer on every transition out of
        // Countdown): the late tick must not start a take.
        let mut timer = CountdownTimer::new();
        timer.start(1);
        timer.cancel();
        assert_eq!(timer.tick(FrameState::Encoding), None);
        assert_eq!(timer.tick(FrameState::Countdown), None);
        // Even without the explicit cancel, a tick arriving in
        // any non-Countdown state is stale and disarms.
        let mut timer = CountdownTimer::new();
        timer.start(1);
        assert_eq!(timer.tick(FrameState::Encoding), None);
        assert!(!timer.is_active());
        assert_eq!(timer.tick(FrameState::Countdown), None);
    }

    #[test]
    fn countdown_poll_reaches_recording_despite_lost_ticks() {
        // Regression (beta.3 hardware): the countdown stuck on
        // "Recording in 3…" when timer wakeups did not arrive
        // once per second. Deadline polling must still count
        // down and start, however the wakeups coalesce.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 1_000);
        assert_eq!(timer.remaining(), Some(3));
        // No displayed change before the first boundary.
        assert_eq!(timer.poll(FrameState::Countdown, 1_999), None);
        assert_eq!(
            timer.poll(FrameState::Countdown, 2_000),
            Some(CountdownTick::Remaining(2))
        );
        // Repeated polls inside the same second are quiet.
        assert_eq!(timer.poll(FrameState::Countdown, 2_500), None);
        assert_eq!(
            timer.poll(FrameState::Countdown, 3_000),
            Some(CountdownTick::Remaining(1))
        );
        assert_eq!(
            timer.poll(FrameState::Countdown, 4_000),
            Some(CountdownTick::Start)
        );
        assert!(!timer.is_active());
        assert_eq!(timer.poll(FrameState::Countdown, 5_000), None);

        // Every wakeup lost until well past the deadline: the
        // first poll still starts the take, exactly once,
        // instead of replaying the missed seconds.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 0);
        assert_eq!(
            timer.poll(FrameState::Countdown, 30_000),
            Some(CountdownTick::Start)
        );
        assert_eq!(timer.poll(FrameState::Countdown, 31_000), None);

        // Wakeup timeouts land on the displayed-second
        // boundaries and then on the deadline itself.
        let mut timer = CountdownTimer::new();
        assert_eq!(timer.ms_until_next_change(0), None);
        timer.start_at(3, 1_000);
        assert_eq!(timer.ms_until_next_change(1_000), Some(1_000));
        assert_eq!(timer.ms_until_next_change(1_400), Some(600));
        assert_eq!(timer.ms_until_next_change(3_999), Some(1));
        assert_eq!(timer.ms_until_next_change(4_000), Some(0));
        assert_eq!(timer.ms_until_next_change(9_000), Some(0));
    }

    #[test]
    fn countdown_loop_polling_without_timer_messages_reaches_start() {
        // Regression (CI frame_selftest): a message pump that
        // only dispatched messages never delivered WM_TIMER,
        // so the countdown held before the deadline and never
        // reached recording. Simulate both host loops polling
        // the deadline with no timer messages at all: the
        // product loop's capped wait-timeout cadence and a
        // coarse external pump cadence. Each must start the
        // take at the deadline, exactly once, never before.
        for cadence_ms in [250_u64, 25, 1_000] {
            let mut timer = CountdownTimer::new();
            timer.start_at(3, 10_000);
            let mut now = 10_000_u64;
            let mut starts = 0;
            // Bounded iterations: a stalled countdown fails
            // here instead of hanging the test.
            for _ in 0..1_000 {
                match timer.poll(FrameState::Countdown, now) {
                    Some(CountdownTick::Start) => {
                        starts += 1;
                        assert!(now >= 13_000, "started early at {now}");
                        break;
                    }
                    _ => assert!(now < 13_000 + cadence_ms, "stalled past deadline"),
                }
                let wait = timer
                    .ms_until_next_change(now)
                    .expect("live countdown has a next change")
                    .clamp(1, cadence_ms);
                now += wait;
            }
            assert_eq!(starts, 1, "cadence {cadence_ms} ms");
            assert_eq!(timer.poll(FrameState::Countdown, now + 5_000), None);
        }
    }

    #[test]
    fn countdown_poll_cancel_and_supersede_still_disarm() {
        // Cancel before the deadline: a poll at/past it must
        // not start a take.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 0);
        timer.cancel();
        assert_eq!(timer.poll(FrameState::Countdown, 3_000), None);
        assert_eq!(timer.ms_until_next_change(3_000), None);
        // State settled elsewhere (Encoding pushed): the poll
        // is stale and disarms, even past the deadline.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 0);
        assert_eq!(timer.poll(FrameState::Encoding, 3_000), None);
        assert!(!timer.is_active());
        assert_eq!(timer.poll(FrameState::Countdown, 3_000), None);
    }

    #[test]
    fn countdown_poll_after_shell_close_emits_nothing() {
        // Regression (PR #4 review): closing the shell during
        // a delayed start killed the timer wakeups but left
        // the deadline armed, so a host still polling after
        // close emitted Record from the closed shell. The
        // destroyed guard must emit nothing, even past the
        // deadline, and leave the timer disarmed.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 0);
        assert_eq!(
            timer.poll_unless_destroyed(FrameState::Countdown, true, 30_000),
            None
        );
        assert!(!timer.is_active());
        assert_eq!(timer.remaining(), None);
        // No later poll can revive it, whatever state reads.
        assert_eq!(
            timer.poll_unless_destroyed(FrameState::Countdown, false, 31_000),
            None
        );
        assert_eq!(timer.poll(FrameState::Countdown, 32_000), None);
        // The guard does not disturb a live shell: polling
        // before close still counts down and starts once.
        let mut timer = CountdownTimer::new();
        timer.start_at(3, 0);
        assert_eq!(
            timer.poll_unless_destroyed(FrameState::Countdown, false, 1_000),
            Some(CountdownTick::Remaining(2))
        );
        assert_eq!(
            timer.poll_unless_destroyed(FrameState::Countdown, false, 3_000),
            Some(CountdownTick::Start)
        );
    }

    #[test]
    fn stale_idle_push_does_not_kill_live_countdown() {
        // The app is Idle throughout the frame-local countdown,
        // so an Idle push during it is stale and ignored; any
        // informed state still supersedes.
        assert!(countdown_survives_state_push(
            FrameState::Countdown,
            FrameState::Idle,
            true
        ));
        for pushed in [
            FrameState::Countdown,
            FrameState::Recording,
            FrameState::Paused,
            FrameState::Encoding,
        ] {
            assert!(!countdown_survives_state_push(
                FrameState::Countdown,
                pushed,
                true
            ));
        }
        // No live countdown (or not in Countdown): Idle pushes
        // apply as before, e.g. correcting a rejected Record.
        assert!(!countdown_survives_state_push(
            FrameState::Countdown,
            FrameState::Idle,
            false
        ));
        assert!(!countdown_survives_state_push(
            FrameState::Recording,
            FrameState::Idle,
            true
        ));
        assert!(!countdown_survives_state_push(
            FrameState::Idle,
            FrameState::Idle,
            false
        ));
    }

    #[test]
    fn toolbar_row_position_excludes_temporary_strips() {
        let m = FrameMetrics::default();
        let row = (300, 900);
        // No strip: row and window tops coincide.
        assert_eq!(toolbar_window_position(row, m, false, false), row);
        assert_eq!(toolbar_row_position(row, m, false, false), row);
        // Toast visible at quit: the window top sits a toast
        // strip above the row, but the persisted row position
        // is unchanged, and restoring with no strip puts the
        // window (and row) back at the row position — no shift
        // up by the strip height.
        let toast_window = toolbar_window_position(row, m, true, false);
        assert_eq!(toast_window.1, row.1 - m.scaled(38.0));
        assert_eq!(toolbar_row_position(toast_window, m, true, false), row);
        assert_eq!(toolbar_window_position(row, m, false, false), row);
        // Restore compensates for the strip currently showing
        // (welcome at launch), and every combination round-trips.
        for toast in [false, true] {
            for welcome in [false, true] {
                let window = toolbar_window_position(row, m, toast, welcome);
                assert_eq!(toolbar_row_position(window, m, toast, welcome), row);
            }
        }
        let welcome_window = toolbar_window_position(row, m, false, true);
        assert_eq!(welcome_window.1, row.1 - m.scaled(66.0));
        // Scales with DPI.
        let m192 = FrameMetrics::for_dpi(192);
        assert_eq!(
            toolbar_row_position(
                toolbar_window_position(row, m192, true, true),
                m192,
                true,
                true
            ),
            row
        );
    }

    #[test]
    fn toolbar_placement_anchor_prevents_mixed_dpi_bounce() {
        // Two side-by-side monitors; the row anchor sits on the
        // left one near the boundary. A narrow countdown
        // toolbar's centre is on the left, a wide idle
        // toolbar's centre crosses to the right — selecting the
        // monitor by centre (the old behaviour) would clamp
        // into the right work area, and the DPI rescale that
        // follows could bounce it back.
        let left = Region::new(0, 0, 1920, 1040);
        let right = Region::new(1920, 0, 1920, 1040);
        let work_areas = [left, right];
        let row = (1700, 900);
        let m = FrameMetrics::default();
        assert_eq!(select_toolbar_work_area(row, &work_areas), Some(left));
        // Narrow (countdown) and wide (idle) widths both place
        // inside the left work area, and repeating placement
        // for the same row/size is a fixed point.
        let narrow = place_toolbar(row, m, false, false, (300, 48), &work_areas);
        assert_eq!(narrow, Some((1620, 900)));
        let wide = place_toolbar(row, m, false, false, (700, 48), &work_areas);
        assert_eq!(wide, Some((1220, 900)));
        assert_eq!(
            place_toolbar(row, m, false, false, (700, 48), &work_areas),
            wide
        );
        // A DPI rescale (metrics and size grow) still selects
        // the anchor's work area.
        let m192 = FrameMetrics::for_dpi(192);
        assert_eq!(
            place_toolbar(row, m192, false, false, (1400, 96), &work_areas),
            Some((520, 900))
        );
        // An anchor dragged onto the right monitor selects it,
        // and a stale anchor outside every work area falls back
        // to the nearest one.
        assert_eq!(
            select_toolbar_work_area((2000, 900), &work_areas),
            Some(right)
        );
        assert_eq!(
            select_toolbar_work_area((-500, 900), &work_areas),
            Some(left)
        );
        assert_eq!(select_toolbar_work_area(row, &[]), None);
    }

    #[test]
    fn toolbar_wider_than_twice_anchor_stays_centred_on_anchor() {
        // Small anchor monitor between two neighbours; at high
        // scaling the idle toolbar is 2.5x the anchor's width.
        // Aligning to the anchor's left edge (the old clamp)
        // would put 960 px on the right neighbour against
        // 640 px on the anchor, so the OS would treat the
        // neighbour as the window's monitor and rescale for
        // its DPI — and the narrower countdown width could
        // then flip the majority back, bouncing placement.
        let left = Region::new(-1920, 0, 1920, 1040);
        let anchor = Region::new(0, 0, 640, 1040);
        let right = Region::new(640, 0, 1920, 1040);
        let work_areas = [left, anchor, right];
        let row = (100, 900);
        let m = FrameMetrics::default();
        assert_eq!(select_toolbar_work_area(row, &work_areas), Some(anchor));
        // Centred on the anchor: spill split equally, anchor
        // fully covered, no neighbour holds more than it.
        let wide = place_toolbar(row, m, false, false, (1600, 48), &work_areas);
        assert_eq!(wide, Some((-480, 900)));
        let overlap = |work: Region| -> i32 {
            let x = wide.unwrap().0;
            (x + 1600).min(work.x + work.width as i32) - x.max(work.x)
        };
        assert_eq!(overlap(anchor), 640);
        assert!(overlap(left) <= overlap(anchor));
        assert!(overlap(right) <= overlap(anchor));
        // Fixed point across morphs: narrow countdown width
        // clamps inside the anchor, wide idle width re-centres
        // on it, and repeating either placement is stable.
        assert_eq!(
            place_toolbar(row, m, false, false, (300, 48), &work_areas),
            Some((100, 900))
        );
        assert_eq!(
            place_toolbar(row, m, false, false, (1600, 48), &work_areas),
            wide
        );
        // The displayed top-left of the centred window sits on
        // the left neighbour; the anchor point adopted from it
        // (drag end, persistence) must still select the anchor,
        // and placing from that point re-centres identically.
        let adopted = toolbar_anchor_point(wide.unwrap(), anchor);
        assert_eq!(adopted, (0, 900));
        assert_eq!(select_toolbar_work_area(adopted, &work_areas), Some(anchor));
        assert_eq!(
            place_toolbar(adopted, m, false, false, (1600, 48), &work_areas),
            wide
        );
        // Oversized on the vertical axis centres the same way;
        // a fitting axis still clamps to the requested spot.
        assert_eq!(
            clamp_toolbar_position((100, 900), (300, 2600), anchor),
            (100, -780)
        );
        assert_eq!(
            clamp_toolbar_position((-50, 5000), (720, 48), Region::new(0, 0, 1920, 1040)),
            (0, 992)
        );
    }

    #[test]
    fn fitted_toolbar_keeps_every_control_inside_work_area() {
        // Idle row at 200% scaling is far wider than a small
        // monitor's work area; centred, its left end (Mode)
        // would spill off-screen. Fitted, the whole row —
        // Mode included — stays inside the work area.
        let m = FrameMetrics::for_dpi(192);
        let settings = ToolbarSettings::default();
        let region = Region::new(0, 0, 1280, 720);
        let display = ToolbarDisplay::default();
        let natural = toolbar_layout(ToolbarState::Idle, &settings, region, &display, m);
        assert!(natural.width > 1366, "natural {}", natural.width);
        for max in [1366, 1024, 800] {
            let fitted = toolbar_layout_fitted(
                ToolbarState::Idle,
                &settings,
                region,
                &display,
                m,
                Some(max),
            );
            assert_eq!(fitted.width, max);
            assert_eq!(fitted.items.len(), natural.items.len());
            let mut previous_end = 0;
            for item in &fitted.items {
                assert!(item.rect.x >= previous_end, "{:?} overlap", item.control);
                assert!(item.rect.width >= 8, "{:?} too narrow", item.control);
                assert!(item.rect.x + item.rect.width as i32 <= max);
                previous_end = item.rect.x + item.rect.width as i32;
            }
            let mode = fitted.item(ToolbarControl::Mode).unwrap();
            assert!(mode.rect.x >= 0 && mode.rect.x + mode.rect.width as i32 <= max);
        }
        // A max width above the natural width changes nothing.
        let roomy = toolbar_layout_fitted(
            ToolbarState::Idle,
            &settings,
            region,
            &display,
            m,
            Some(natural.width + 100),
        );
        assert_eq!(roomy, natural);
        // Mode cycling wraps in menu order (M key).
        assert_eq!(CaptureMode::Region.next(), CaptureMode::Window);
        assert_eq!(CaptureMode::Window.next(), CaptureMode::FullScreen);
        assert_eq!(CaptureMode::FullScreen.next(), CaptureMode::Region);
    }

    #[test]
    fn fitted_strips_stay_inside_narrow_toolbar() {
        // At 200% scaling the natural custom-size strip is
        // ~696 px and the welcome strip ~612 px; a toolbar
        // fitted to a narrower work area must shrink both
        // strips with it — Cancel reachable, welcome controls
        // not overlapping.
        let m = FrameMetrics::for_dpi(192);
        for width in [500, 400, 320] {
            let custom = custom_entry_layout_fitted(m, 0, width);
            let mut previous_end = 0;
            for rect in custom {
                assert!(rect.x >= previous_end, "custom overlap at {width}");
                assert!(rect.width >= 8, "custom too narrow at {width}");
                assert!(
                    rect.x + rect.width as i32 <= width,
                    "custom spill at {width}"
                );
                previous_end = rect.x + rect.width as i32;
            }
            let (checkbox, dismiss) = welcome_layout_fitted(m, 0, width);
            assert!(
                checkbox.x + checkbox.width as i32 <= dismiss.x,
                "welcome overlap at {width}"
            );
            assert!(dismiss.x + dismiss.width as i32 <= width);
            assert!(checkbox.width >= 8 && dismiss.width >= 8);
        }
        // Roomy widths keep the natural layouts: custom strip
        // left-aligned at natural size, welcome dismiss
        // right-aligned.
        let custom = custom_entry_layout_fitted(m, 0, 1600);
        assert_eq!(custom[0].x, m.scaled(10.0));
        assert_eq!(custom[0].width, m.scaled(72.0) as u32);
        let (checkbox, dismiss) = welcome_layout_fitted(m, 0, 1600);
        assert_eq!(checkbox.width, m.scaled(190.0) as u32);
        assert_eq!(dismiss.x, 1600 - m.scaled(96.0));
        assert_eq!(dismiss.width, m.scaled(84.0) as u32);
    }

    #[test]
    fn interior_inset_clears_frame_at_high_dpi() {
        // The self-test geometry: 484x384 region, 10x10 grid.
        // Every grid point must be Interior at any DPI,
        // including 192 where the 52 px handle hit target
        // reaches 26 px into the region (a fixed 20 px inset
        // lands on the frame there).
        let region = Region::new(214, 214, 484, 384);
        for dpi in [96, 120, 144, 192] {
            let m = FrameMetrics::for_dpi(dpi);
            let window = window_rect(region, m);
            let inset = interior_inset(m);
            let mut interior = 0;
            for row in 0..10 {
                for col in 0..10 {
                    let point = (
                        m.border + inset + (region.width as i32 - 2 * inset) * col / 9,
                        m.border + inset + (region.height as i32 - 2 * inset) * row / 9,
                    );
                    if hit_zone(point, window, m, FrameState::Idle) == Zone::Interior {
                        interior += 1;
                    }
                }
            }
            assert_eq!(interior, 100, "dpi {dpi} inset {inset}");
        }
        let m192 = FrameMetrics::for_dpi(192);
        assert_eq!(m192.handle_hit(), 52);
        assert!(interior_inset(m192) > 26);
        // The old fixed 20 px inset hits the corner handle at
        // 192 DPI.
        let window = window_rect(region, m192);
        assert_ne!(
            hit_zone(
                (m192.border + 20, m192.border + 20),
                window,
                m192,
                FrameState::Idle
            ),
            Zone::Interior
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn stub_is_unsupported() {
        assert!(matches!(
            FrameWindow::new(FrameConfig::default(), Box::new(|_| {})),
            Err(FrameError::Unsupported)
        ));
        // Stub handle accepts the full setter surface.
        let handle = FrameHandle;
        handle.set_toolbar_state(ToolbarState::Encoding);
        handle.set_elapsed(7);
        handle.set_size_estimate(Some((500, 1_000)));
        handle.set_encoding_progress(Some(0.5));
        handle.show_toast("hello");
        handle.set_welcome_prompt(true);
        handle.start_drag_select();
    }

    #[test]
    fn handle_is_clone_and_send() {
        fn assert_clone_send<T: Clone + Send>() {}
        assert_clone_send::<FrameHandle>();
        // The relaunch message value is a cross-process contract.
        assert_eq!(WM_APP_SHOW, 0x8000 + 7);
        // Default config preserves the restored-region startup.
        let config = FrameConfig::default();
        assert!(config.restored_region);
        assert_eq!(config.region, Region::new(200, 200, 800, 450));
    }
}
