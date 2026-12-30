//! CropLoop native capture frame (M2, Windows first).
//!
//! The frame is a native window shaped so the recorded interior is
//! *not part of the window at all* (Windows: `SetWindowRgn` with a
//! hollow interior, proven in Spike 1). Clicks inside therefore go
//! to the app underneath by construction — no hit-test forwarding
//! tricks, no webview, idle RAM budget ≤60 MB (plan §4).
//!
//! This crate owns frame geometry, state and user *intents* only.
//! Recording itself is M3/M4: the app receives [`FrameEvent`]s and
//! decides what Record/Pause/Stop mean. The frame validates state
//! transitions and locks resize while recording/paused (plan §3:
//! frame movable while recording, resize locked, UI explains why).

use croploop_core::Region;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{FrameHandle, FrameWindow};

/// `WM_APP + 7`: posted to the frame window to show it and bring it
/// topmost. Used by [`FrameHandle::show`] and by a second CropLoop
/// process relaunching while the first is already running
/// (single-instance handoff, M4): the second process finds the
/// `CropLoopFrame` window class and posts this message, then exits.
/// The numeric value is part of the cross-process contract; do not
/// renumber. (`WM_APP` is `0x8000`.) `wParam == 1` additionally
/// asks the app to open its settings/help window (relaunch with
/// `--settings`); any other wParam is a plain show.
pub const WM_APP_SHOW: u32 = 0x8000 + 7;

/// Recording state shown by the frame border/toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameState {
    #[default]
    Idle,
    Recording,
    Paused,
}

impl FrameState {
    /// Resize is locked while a take is in progress; moving is not.
    pub fn resize_locked(self) -> bool {
        matches!(self, FrameState::Recording | FrameState::Paused)
    }
}

/// What the user asked for. Intents only — no recording happens here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameIntent {
    Record,
    Pause,
    Resume,
    Stop,
    /// Stop and discard the take.
    Cancel,
    Close,
    /// Region moved/resized/preset/numeric entry; see event region.
    RegionChanged,
    /// Border or empty toolbar clicked (also used by the self-test
    /// to prove border/toolbar clicks land on the frame).
    FrameClicked,
    /// Open the app's settings/help window (relaunch handoff).
    OpenSettings,
}

/// Event delivered to the app callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEvent {
    pub intent: FrameIntent,
    pub region: Region,
    pub state: FrameState,
}

/// Valid state transition for an intent, or `None` if the intent is
/// not available in `state` (button drawn disabled, click ignored).
pub fn transition(state: FrameState, intent: FrameIntent) -> Option<FrameState> {
    use FrameIntent as I;
    use FrameState as S;
    match (state, intent) {
        (S::Idle, I::Record) => Some(S::Recording),
        (S::Recording, I::Pause) => Some(S::Paused),
        (S::Paused, I::Resume) => Some(S::Recording),
        (S::Recording | S::Paused, I::Stop | I::Cancel) => Some(S::Idle),
        (_, I::Close | I::RegionChanged | I::FrameClicked | I::OpenSettings) => Some(state),
        _ => None,
    }
}

/// Size presets offered in the toolbar (plan §3).
pub const PRESETS: [(u32, u32); 3] = [(800, 450), (1280, 720), (640, 360)];

/// Smallest recorded region; below this the toolbar stops fitting
/// and GIFs stop being useful.
pub const MIN_REGION: (u32, u32) = (160, 90);

/// Border/toolbar thickness in physical px at the current DPI.
/// Base values at 96 DPI match Spike 1 (8 px border, 40 px toolbar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetrics {
    pub border: i32,
    pub toolbar: i32,
}

impl FrameMetrics {
    pub fn for_dpi(dpi: u32) -> Self {
        let scale = f64::from(dpi.max(48)) / 96.0;
        Self {
            border: ((8.0 * scale).round() as i32).max(4),
            toolbar: ((40.0 * scale).round() as i32).max(24),
        }
    }
}

impl Default for FrameMetrics {
    fn default() -> Self {
        Self::for_dpi(96)
    }
}

/// Outer window rect for a recorded `region`: border on the sides
/// and bottom, toolbar strip above the border at the top. The
/// toolbar and border are outside the recorded area.
pub fn window_rect(region: Region, m: FrameMetrics) -> Region {
    Region::new(
        region.x - m.border,
        region.y - m.border - m.toolbar,
        (region.width as i32 + 2 * m.border) as u32,
        (region.height as i32 + 2 * m.border + m.toolbar) as u32,
    )
}

/// Recorded region for an outer window rect (inverse of
/// [`window_rect`]).
pub fn region_from_window(window: Region, m: FrameMetrics) -> Region {
    Region::new(
        window.x + m.border,
        window.y + m.border + m.toolbar,
        (window.width as i32 - 2 * m.border).max(0) as u32,
        (window.height as i32 - 2 * m.border - m.toolbar).max(0) as u32,
    )
}

/// Which border edge/corner a point is on (resize handles).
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

/// Toolbar buttons, left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarButton {
    Record,
    Pause,
    Stop,
    Cancel,
    Close,
}

/// Hit-test zones in window-client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// Recorded interior. On Windows this area is not part of the
    /// window, so the frame never actually receives these clicks;
    /// the zone exists for geometry completeness/tests.
    Interior,
    Border(Edge),
    Toolbar,
    Button(ToolbarButton),
    Preset(usize),
    /// Numeric width/height edit boxes (native child controls).
    SizeEdit,
}

/// One toolbar element rectangle in client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarItem {
    pub zone: Zone,
    pub rect: Region,
}

fn scaled(v: f64, m: FrameMetrics) -> i32 {
    // Toolbar layout is designed at 40 px height; scale by toolbar.
    (v * f64::from(m.toolbar) / 40.0).round() as i32
}

/// Toolbar layout for a window `window_width` px wide. Buttons on
/// the left, presets in the middle, numeric size edits and Close on
/// the right. Gaps between groups are plain [`Zone::Toolbar`]
/// (drag handle). When resize is locked the presets are replaced by
/// the "resize locked" hint, so they are omitted from the layout.
pub fn toolbar_layout(window_width: i32, m: FrameMetrics, state: FrameState) -> Vec<ToolbarItem> {
    let t = m.toolbar;
    let btn = scaled(34.0, m);
    let mut items = Vec::new();
    let mut x = m.border;
    for button in [
        ToolbarButton::Record,
        ToolbarButton::Pause,
        ToolbarButton::Stop,
        ToolbarButton::Cancel,
    ] {
        items.push(ToolbarItem {
            zone: Zone::Button(button),
            rect: Region::new(x, 0, btn as u32, t as u32),
        });
        x += btn;
    }
    if !state.resize_locked() {
        x += scaled(10.0, m);
        let preset_w = scaled(66.0, m);
        for i in 0..PRESETS.len() {
            items.push(ToolbarItem {
                zone: Zone::Preset(i),
                rect: Region::new(x, 0, preset_w as u32, t as u32),
            });
            x += preset_w;
        }
    }
    // Right-aligned: Close, then height edit, "×", width edit.
    let close_w = scaled(30.0, m);
    items.push(ToolbarItem {
        zone: Zone::Button(ToolbarButton::Close),
        rect: Region::new(window_width - close_w, 0, close_w as u32, t as u32),
    });
    let edit_w = scaled(48.0, m);
    let edit_h = scaled(22.0, m);
    let edit_y = (t - edit_h) / 2;
    let h_x = window_width - close_w - scaled(6.0, m) - edit_w;
    let w_x = h_x - scaled(14.0, m) - edit_w;
    items.push(ToolbarItem {
        zone: Zone::SizeEdit,
        rect: Region::new(w_x, edit_y, edit_w as u32, edit_h as u32),
    });
    items.push(ToolbarItem {
        zone: Zone::SizeEdit,
        rect: Region::new(h_x, edit_y, edit_w as u32, edit_h as u32),
    });
    items
}

/// Hit-test a client-coordinate point against the frame geometry.
pub fn hit_zone(point: (i32, i32), window: Region, m: FrameMetrics, state: FrameState) -> Zone {
    let (px, py) = point;
    let (w, h) = (window.width as i32, window.height as i32);
    if py < m.toolbar {
        for item in toolbar_layout(w, m, state) {
            let r = item.rect;
            if px >= r.x && px < r.x + r.width as i32 && py >= r.y && py < r.y + r.height as i32 {
                return item.zone;
            }
        }
        return Zone::Toolbar;
    }
    let b = m.border;
    let left = px < b;
    let right = px >= w - b;
    let top = py < m.toolbar + b;
    let bottom = py >= h - b;
    match (left, right, top, bottom) {
        (true, _, true, _) => Zone::Border(Edge::TopLeft),
        (_, true, true, _) => Zone::Border(Edge::TopRight),
        (true, _, _, true) => Zone::Border(Edge::BottomLeft),
        (_, true, _, true) => Zone::Border(Edge::BottomRight),
        (true, ..) => Zone::Border(Edge::Left),
        (_, true, ..) => Zone::Border(Edge::Right),
        (_, _, true, _) => Zone::Border(Edge::Top),
        (_, _, _, true) => Zone::Border(Edge::Bottom),
        _ => Zone::Interior,
    }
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

/// Clamp a region into a monitor work area: shrink to fit if larger
/// than the work area, then move to fit. The region always ends up
/// within one monitor (plan §6).
pub fn clamp_region(region: Region, work: Region) -> Region {
    let w = region.width.min(work.width).max(1);
    let h = region.height.min(work.height).max(1);
    let x = region
        .x
        .clamp(work.x, work.x + work.width as i32 - w as i32);
    let y = region
        .y
        .clamp(work.y, work.y + work.height as i32 - h as i32);
    Region::new(x, y, w, h)
}

/// Apply a size preset at the region's current origin, clamped to
/// the work area.
pub fn apply_preset(region: Region, preset: (u32, u32), work: Region) -> Region {
    clamp_region(Region::new(region.x, region.y, preset.0, preset.1), work)
}

/// Frame creation options.
#[derive(Debug, Clone, Copy)]
pub struct FrameConfig {
    pub region: Region,
    pub state: FrameState,
}

impl Default for FrameConfig {
    fn default() -> Self {
        Self {
            region: Region::new(200, 200, PRESETS[0].0, PRESETS[0].1),
            state: FrameState::Idle,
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

/// Callback receiving frame intents.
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
        pub fn set_region_size(&self, _width: u32, _height: u32) {}
        pub fn close(&self) {}
    }

    /// Non-Windows stub: same API, always [`FrameError::Unsupported`]
    /// until the macOS/Wayland/X11 milestones.
    pub struct FrameWindow {
        region: Region,
        state: FrameState,
    }

    impl FrameWindow {
        pub fn new(config: FrameConfig, _callback: FrameCallback) -> Result<Self, FrameError> {
            Err(FrameError::Unsupported).map(|()| Self {
                region: config.region,
                state: config.state,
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
        pub fn set_region(&mut self, region: Region) {
            self.region = region;
        }
        pub fn set_state(&mut self, state: FrameState) {
            self.state = state;
        }
        pub fn close(&mut self) {}
        /// Raw OS window handle (HWND as isize on Windows), 0 here.
        pub fn raw_handle(&self) -> isize {
            0
        }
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
        let region = Region::new(208, 228, 484, 384);
        let window = window_rect(region, m);
        assert_eq!(window, Region::new(200, 180, 500, 440));
        assert_eq!(region_from_window(window, m), region);
    }

    #[test]
    fn metrics_scale_with_dpi() {
        assert_eq!(
            FrameMetrics::for_dpi(96),
            FrameMetrics {
                border: 8,
                toolbar: 40
            }
        );
        assert_eq!(
            FrameMetrics::for_dpi(192),
            FrameMetrics {
                border: 16,
                toolbar: 80
            }
        );
        assert_eq!(FrameMetrics::for_dpi(120).toolbar, 50);
    }

    #[test]
    fn hit_zones() {
        let m = FrameMetrics::default();
        let window = Region::new(200, 180, 500, 440);
        // Interior (hole) centre, client coords.
        assert_eq!(
            hit_zone((250, 240), window, m, FrameState::Idle),
            Zone::Interior
        );
        // Left border, bottom border, corner.
        assert_eq!(
            hit_zone((4, 240), window, m, FrameState::Idle),
            Zone::Border(Edge::Left)
        );
        assert_eq!(
            hit_zone((250, 436), window, m, FrameState::Idle),
            Zone::Border(Edge::Bottom)
        );
        assert_eq!(
            hit_zone((496, 436), window, m, FrameState::Idle),
            Zone::Border(Edge::BottomRight)
        );
        // Record button and a preset.
        assert_eq!(
            hit_zone((20, 20), window, m, FrameState::Idle),
            Zone::Button(ToolbarButton::Record)
        );
        let layout = toolbar_layout(500, m, FrameState::Idle);
        let preset = layout.iter().find(|i| i.zone == Zone::Preset(0)).unwrap();
        assert_eq!(
            hit_zone((preset.rect.x + 2, 20), window, m, FrameState::Idle),
            Zone::Preset(0)
        );
        // Presets disappear (hint instead) while recording.
        assert!(toolbar_layout(500, m, FrameState::Recording)
            .iter()
            .all(|i| !matches!(i.zone, Zone::Preset(_))));
    }

    #[test]
    fn resize_honours_min_and_anchor() {
        let r = Region::new(100, 100, 800, 450);
        assert_eq!(
            resize_region(r, Edge::Right, 50, 0),
            Region::new(100, 100, 850, 450)
        );
        // Left edge drag keeps the right edge anchored.
        assert_eq!(
            resize_region(r, Edge::Left, 50, 0),
            Region::new(150, 100, 750, 450)
        );
        // Cannot shrink below minimum.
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
    }

    #[test]
    fn clamp_and_preset_stay_in_work_area() {
        let work = Region::new(0, 0, 1920, 1040);
        assert_eq!(
            clamp_region(Region::new(1800, 900, 800, 450), work),
            Region::new(1120, 590, 800, 450)
        );
        assert_eq!(
            clamp_region(Region::new(-50, -50, 4000, 2000), work),
            Region::new(0, 0, 1920, 1040)
        );
        assert_eq!(
            apply_preset(Region::new(100, 100, 10, 10), PRESETS[1], work),
            Region::new(100, 100, 1280, 720)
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
        assert_eq!(transition(S::Idle, I::Pause), None);
        assert_eq!(transition(S::Idle, I::Stop), None);
        assert_eq!(transition(S::Recording, I::Record), None);
        assert!(!S::Idle.resize_locked());
        assert!(S::Recording.resize_locked());
        assert!(S::Paused.resize_locked());
    }

    #[cfg(not(windows))]
    #[test]
    fn stub_is_unsupported() {
        assert!(matches!(
            FrameWindow::new(FrameConfig::default(), Box::new(|_| {})),
            Err(FrameError::Unsupported)
        ));
    }

    #[test]
    fn handle_is_clone_and_send() {
        fn assert_clone_send<T: Clone + Send>() {}
        assert_clone_send::<FrameHandle>();
        // The relaunch message value is a cross-process contract.
        assert_eq!(WM_APP_SHOW, 0x8000 + 7);
    }
}
