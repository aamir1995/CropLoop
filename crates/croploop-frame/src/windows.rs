//! Windows shell: selection rectangle, floating toolbar and
//! drag-select overlay as three native windows on one frame
//! thread, sharing one [`Inner`] state.
//!
//! * Selection: borderless always-on-top window shaped by
//!   `SetWindowRgn` to the border ring plus handle/tag overlaps;
//!   the recorded interior is excluded from the window region, so
//!   clicks there are delivered by the OS to the app underneath
//!   (Spike 1). The ring is rendered with per-pixel alpha
//!   (`UpdateLayeredWindow`): invisible (alpha 1) but still
//!   hit-testable, so only the dotted border, handles and pills
//!   are visible while the whole ring grabs drags. `HTTRANSPARENT` is deliberately never
//!   used (it only forwards within the same thread).
//! * Toolbar: layered window with uniform alpha (acrylic
//!   approximation), rounded-corner region (8 px at 96 DPI),
//!   drop shadow, Segoe UI Variable text, dark/light following
//!   the system, native popup menus with warning text, native
//!   tooltips. High-contrast mode drops translucency.
//! * Overlay: full-monitor per-pixel-alpha dim; the drag/hover
//!   rectangle is nearly transparent (alpha 1) so it stays
//!   undimmed yet keeps receiving hover and clicks.
//!
//! All three windows, and the toolbar/selection tooltip
//! windows, ask for `WDA_EXCLUDEFROMCAPTURE` so the shell does
//! not appear in recordings even where it overlaps the region
//! (best effort; older Windows ignores it).
//!
//! Drag/resize are manual (mouse capture + `SetWindowPos`) rather
//! than `WM_NCHITTEST` sizing codes, so border clicks are visible
//! to the frame and resize-lock behaviour is fully ours.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use croploop_core::Region;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetColorizationColor, DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Controls::{
    EM_SETSEL, TOOLTIPS_CLASS, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_DELTOOLW, TTM_SETMAXTIPWIDTH,
    TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{
    apply_preset, clamp_region, clamp_toolbar_position, countdown_survives_state_push,
    custom_entry_layout_fitted, default_toolbar_position, delay_menu_label, drag_region,
    elapsed_tag_rect, finalise_drag_region, format_elapsed, format_size_readout, fps_menu_label,
    fullscreen_warning, handle_hit_rects, handle_rects, hit_zone, intersect_region,
    normalise_delay, nudge_region, pick_window_candidate, place_toolbar, preset_menu_label,
    quality_menu_label, resize_region_clamped, select_toolbar_work_area, size_readout_rect,
    toolbar_anchor_point, toolbar_layout_fitted, toolbar_row_position, toolbar_top_strip_height,
    toolbar_window_height, toolbar_window_position, transition, welcome_layout_fitted,
    window_pick_region, window_rect, CaptureMode, CountdownTick, CountdownTimer, Edge,
    FrameCallback, FrameConfig, FrameError, FrameEvent, FrameIntent, FrameMetrics, FrameState,
    QualityChoice, ToolbarControl, ToolbarDisplay, ToolbarSettings, ToolbarState, Zone,
    DELAY_OPTIONS, FPS_OPTIONS, MIN_REGION, PRESETS, WM_APP_SHOW,
};

const WM_APP_APPLY_SIZE: u32 = WM_APP + 1;
/// [`FrameHandle::set_state`]: `wParam` carries the state code.
/// `WM_APP + 7` is [`WM_APP_SHOW`], reserved for show/relaunch.
const WM_APP_SET_STATE: u32 = WM_APP + 2;
/// [`FrameHandle::close`]: destroy the shell windows.
const WM_APP_CLOSE: u32 = WM_APP + 3;
/// [`FrameHandle::set_region_size`]: `wParam` = width, `lParam` =
/// height (physical px). Applied like a toolbar preset (centred,
/// clamped, ignored while resize is locked) and reported back as
/// `RegionChanged`.
const WM_APP_SET_REGION_SIZE: u32 = WM_APP + 4;
/// Drain the cross-thread command queue (newer setters).
const WM_APP_COMMAND: u32 = WM_APP + 8;

/// Timer IDs are per-window, but the toolbar/selection windows
/// are subclassed by the tooltip control and host child edits,
/// and common controls use small IDs (1, 2, 3, …) for their own
/// internal timers. Use IDs far from that range so an internal
/// `SetTimer`/`KillTimer` on a shell window can never replace
/// or kill one of ours (a replaced/killed countdown timer was
/// one candidate for the beta.3 stuck-at-3 report; the
/// deadline poll in `countdown_poll` makes delivery robust
/// regardless).
const TIMER_COUNTDOWN: usize = 0xC001;
const TIMER_TOAST: usize = 0xC002;
const TIMER_WINDOW_PICK: usize = 0xC003;

const EDIT_WIDTH_ID: usize = 101;
const EDIT_HEIGHT_ID: usize = 102;

/// Paint keys for per-pixel-alpha rendering, converted to alpha
/// values after drawing and never shown: `KEY_COLOUR` becomes
/// the dim/background alpha, `CLEAR_KEY` becomes alpha 1 (nearly
/// invisible but still hit-testable, unlike alpha 0 or a colour
/// key, which pass mouse clicks through).
const KEY_COLOUR: COLORREF = COLORREF(0x00FF_00FF);
const CLEAR_KEY: COLORREF = COLORREF(0x00FF_FF00);

/// `COLORREF` is `0x00BBGGRR`, but a 32-bit `BI_RGB` DIB pixel
/// is `0x00RRGGBB`: swap the red and blue bytes before comparing
/// a painted key against DIB pixels. (Magenta survives either
/// way; cyan does not.)
const fn dib_pixel(colour: COLORREF) -> u32 {
    ((colour.0 & 0xFF) << 16) | (colour.0 & 0xFF00) | ((colour.0 >> 16) & 0xFF)
}

const KEY_COLOUR_PIXEL: u32 = dib_pixel(KEY_COLOUR);
const CLEAR_KEY_PIXEL: u32 = dib_pixel(CLEAR_KEY);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

const RECORD_RED: COLORREF = rgb(216, 43, 43);
const PAUSED_AMBER: COLORREF = rgb(245, 166, 0);

fn state_from_code(code: usize) -> Option<FrameState> {
    match code {
        0 => Some(FrameState::Idle),
        1 => Some(FrameState::Recording),
        2 => Some(FrameState::Paused),
        3 => Some(FrameState::Countdown),
        4 => Some(FrameState::Encoding),
        _ => None,
    }
}

/// Cross-thread commands from [`FrameHandle`] setters. Payloads
/// (strings, settings) travel through the queue; the window
/// message only wakes the frame thread.
#[derive(Debug)]
enum Command {
    Show { settings: bool },
    SetState(FrameState),
    SetToolbarState(ToolbarState),
    SetRegionSize(u32, u32),
    Close,
    SetRegion(Region),
    SetSettings(ToolbarSettings),
    SetElapsed(u64),
    SetSizeEstimate(Option<(u64, u64)>),
    SetEncodingProgress(Option<f32>),
    Toast(String),
    Welcome(bool),
    SelectionVisible(bool),
    StartDragSelect,
}

type CommandQueue = Arc<Mutex<VecDeque<Command>>>;

/// Off-screen 32-bit DIB for per-pixel-alpha layered windows
/// (selection ring, overlay dim). Reused across repaints;
/// recreated when the window size changes.
struct LayeredSurface {
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u32,
    size: (i32, i32),
}

impl LayeredSurface {
    fn ensure(&mut self, size: (i32, i32)) -> bool {
        if self.size == size && !self.bits.is_null() {
            return true;
        }
        self.dispose();
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.0.is_null() {
                return false;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size.0,
                    biHeight: -size.1,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(_) => {
                    let _ = DeleteDC(dc);
                    return false;
                }
            };
            let old_bitmap = SelectObject(dc, HGDIOBJ(bitmap.0));
            self.dc = dc;
            self.bitmap = bitmap;
            self.old_bitmap = old_bitmap;
            self.bits = bits as *mut u32;
            self.size = size;
            true
        }
    }

    fn dispose(&mut self) {
        unsafe {
            if !self.dc.0.is_null() {
                SelectObject(self.dc, self.old_bitmap);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.dc);
            }
        }
        self.dc = HDC::default();
        self.bitmap = HBITMAP::default();
        self.bits = std::ptr::null_mut();
        self.size = (0, 0);
    }

    /// Paint into the DIB, convert paint keys to alpha, and
    /// present with `UpdateLayeredWindow`.
    fn present(
        &mut self,
        hwnd: HWND,
        position: (i32, i32),
        size: (i32, i32),
        background_alpha: u8,
        paint: impl FnOnce(HDC),
    ) {
        if size.0 <= 0 || size.1 <= 0 || !self.ensure(size) {
            return;
        }
        paint(self.dc);
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(self.bits, (size.0 * size.1) as usize);
            for pixel in pixels {
                let rgb = *pixel & 0x00FF_FFFF;
                *pixel = if rgb == KEY_COLOUR_PIXEL {
                    u32::from(background_alpha) << 24
                } else if rgb == CLEAR_KEY_PIXEL {
                    1 << 24
                } else {
                    0xFF00_0000 | rgb
                };
            }
            let destination = POINT {
                x: position.0,
                y: position.1,
            };
            let extent = SIZE {
                cx: size.0,
                cy: size.1,
            };
            let source = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&destination),
                Some(&extent),
                self.dc,
                Some(&source),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Default for LayeredSurface {
    fn default() -> Self {
        Self {
            dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_bitmap: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            size: (0, 0),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DragMode {
    Move,
    Resize(Edge),
}

#[derive(Clone, Copy)]
struct Drag {
    mode: DragMode,
    start_cursor: POINT,
    start_region: Region,
}

#[derive(Clone, Copy, PartialEq)]
enum OverlayPurpose {
    DragSelect,
    WindowPick,
}

struct Overlay {
    purpose: OverlayPurpose,
    /// Full monitor rect (overlay covers it exactly).
    monitor: Region,
    start: Option<(i32, i32)>,
    current: (i32, i32),
    hover: Option<Region>,
    previous_region: Region,
    previous_mode: CaptureMode,
    /// False at startup with no restored region: Esc closes.
    had_region: bool,
}

struct Inner {
    region: Region,
    state: FrameState,
    settings: ToolbarSettings,
    display: ToolbarDisplay,
    /// Delayed-start countdown; `display.countdown_secs`
    /// mirrors its remaining seconds for painting.
    countdown: CountdownTimer,
    /// Monotonic epoch for the countdown deadline clock
    /// ([`Inner::now_ms`]).
    epoch: Instant,
    metrics: FrameMetrics,
    toolbar_metrics: FrameMetrics,
    callback: FrameCallback,
    queue: CommandQueue,
    hwnd_selection: HWND,
    hwnd_toolbar: HWND,
    hwnd_overlay: HWND,
    edit_width: HWND,
    edit_height: HWND,
    orig_edit_proc: WNDPROC,
    custom_entry: bool,
    welcome: bool,
    welcome_dont_show: bool,
    toast: Option<String>,
    hover: Option<ToolbarControl>,
    pressed: Option<ToolbarControl>,
    selection_drag: Option<Drag>,
    /// Toolbar drag: cursor at grab, displayed main-row
    /// position at grab, and whether the cursor has moved
    /// since the grab (a click without movement must not adopt
    /// a clamp-displaced row as the intended row).
    toolbar_drag: Option<(POINT, (i32, i32), bool)>,
    overlay: Option<Overlay>,
    /// Toolbar *window* top-left as last placed, including any
    /// strip above the row and clamped into the work area.
    /// Events/persistence use the intended row position instead
    /// ([`Inner::row_position`]).
    toolbar_pos: (i32, i32),
    /// Intended main-row top-left, kept separate from the
    /// clamped window position above: when a strip (toast,
    /// welcome) grows the window upward past the top of the
    /// work area, clamping pushes the displayed row down, and
    /// deriving the row from that clamped position would leave
    /// it shifted down once the strip expires. Only explicit
    /// placement (launch, dragging) changes this.
    toolbar_row: (i32, i32),
    /// Work area the toolbar is anchored to, tracked
    /// explicitly rather than re-derived from the row on
    /// every sync: an oversized toolbar (wider than its
    /// monitor at high scaling) is centred on the anchor, so
    /// its displayed top-left sits on a neighbour, and
    /// re-deriving the anchor from the row or window could
    /// flip placement to that neighbour and bounce between
    /// monitors as the width morphs or DPI rescales. Only
    /// explicit placement (launch, dragging across monitors)
    /// changes this; sync re-derives it only if it no longer
    /// matches an enumerated work area (monitor removed,
    /// taskbar resized).
    toolbar_anchor_work: Option<Region>,
    /// Anchor work-area width the toolbar row is fitted into,
    /// refreshed by every sync before sizing: on a monitor
    /// narrower than the natural row the controls shrink to
    /// fit instead of spilling off both sides. `None` until
    /// the first sync (natural width).
    toolbar_fit_width: Option<i32>,
    has_region: bool,
    selection_visible: bool,
    dark: bool,
    high_contrast: bool,
    accent: COLORREF,
    tooltip_toolbar: HWND,
    tooltip_selection: HWND,
    tooltip_texts: Vec<Vec<u16>>,
    tooltip_tool_ids: Vec<usize>,
    tooltip_signature: Vec<String>,
    selection_tooltip_text: Vec<u16>,
    selection_surface: Option<LayeredSurface>,
    overlay_surface: Option<LayeredSurface>,
    shown: bool,
    destroyed: bool,
}

impl Inner {
    /// Milliseconds on the shell's monotonic clock, for the
    /// countdown deadline.
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Message-loop wait timeout while a countdown is live:
    /// wake by the next displayed-second boundary at the
    /// latest, so the countdown advances even if no `WM_TIMER`
    /// is ever delivered. `None` when no countdown is running
    /// (the loop blocks in `GetMessageW` as before).
    fn countdown_wait_ms(&self) -> Option<u32> {
        if !self.countdown.is_active() {
            return None;
        }
        let wait = self.countdown.ms_until_next_change(self.now_ms())?;
        // Cap the wait well below the displayed-second
        // boundary: the loop must re-poll the deadline several
        // times a second even if every wakeup source (WM_TIMER
        // delivery, the wait itself) misbehaves, so progression
        // never hinges on one boundary-timed wakeup landing.
        Some(u32::try_from(wait).unwrap_or(u32::MAX).clamp(1, 250))
    }

    /// Stable main-row top-left to report/persist: the intended
    /// row, excluding any temporary strip above it and any
    /// clamping of the window into the work area, so quitting
    /// while a toast is showing (even one clamped at the top
    /// edge) does not shift the row on the next launch.
    fn row_position(&self) -> (i32, i32) {
        self.toolbar_row
    }

    /// Main-row top-left as currently displayed, derived from
    /// the clamped window position. Differs from
    /// [`Inner::row_position`] only while clamping displaces
    /// the window from its intended row.
    fn displayed_row_position(&self) -> (i32, i32) {
        toolbar_row_position(
            self.toolbar_pos,
            self.toolbar_metrics,
            self.toast.is_some(),
            self.welcome,
        )
    }

    fn emit(&mut self, intent: FrameIntent) {
        let event = FrameEvent {
            intent,
            region: self.region,
            state: self.state,
            settings: self.settings,
            toolbar_position: self.row_position(),
        };
        (self.callback)(event);
    }

    /// Validate an intent against the state machine; emit only
    /// if valid. `next` is applied optimistically except for
    /// Stop / encoding Cancel, where the app settles the state
    /// with a setter (see crate docs).
    fn intent(&mut self, intent: FrameIntent) {
        let Some(next) = transition(self.state, intent) else {
            return;
        };
        let optimistic = !matches!(intent, FrameIntent::Stop)
            && !(intent == FrameIntent::Cancel && self.state == FrameState::Encoding);
        if optimistic {
            self.state = next;
        }
        self.emit(intent);
    }

    fn layout(&self) -> crate::ToolbarLayout {
        toolbar_layout_fitted(
            self.state.into(),
            &self.settings,
            self.region,
            &self.display,
            self.toolbar_metrics,
            self.toolbar_fit_width,
        )
    }

    fn toolbar_size(&self) -> (i32, i32) {
        (
            self.layout().width,
            toolbar_window_height(
                self.toolbar_metrics,
                self.toast.is_some(),
                self.welcome,
                self.custom_entry,
            ),
        )
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn inner_ptr(hwnd: HWND) -> *mut Inner {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Inner }
}

/// Monitor (full rect, work area) nearest a window or point.
fn monitor_areas(hwnd: HWND) -> (Region, Region) {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        monitor_areas_of(monitor)
    }
}

fn monitor_areas_at(point: POINT) -> (Region, Region) {
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        monitor_areas_of(monitor)
    }
}

fn monitor_areas_of(monitor: HMONITOR) -> (Region, Region) {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let full = info.rcMonitor;
            let work = info.rcWork;
            return (
                Region::new(
                    full.left,
                    full.top,
                    (full.right - full.left) as u32,
                    (full.bottom - full.top) as u32,
                ),
                Region::new(
                    work.left,
                    work.top,
                    (work.right - work.left) as u32,
                    (work.bottom - work.top) as u32,
                ),
            );
        }
    }
    let fallback = Region::new(0, 0, 1920, 1080);
    (fallback, fallback)
}

/// Work areas of every monitor, for anchor-based toolbar
/// placement ([`crate::place_toolbar`]).
fn monitor_work_areas() -> Vec<Region> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let areas = unsafe { &mut *(data.0 as *mut Vec<Region>) };
        areas.push(monitor_areas_of(monitor).1);
        BOOL(1)
    }
    let mut areas: Vec<Region> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut areas as *mut Vec<Region> as isize),
        );
    }
    areas
}

/// Full monitor rect the region sits on (clamp bounds; the
/// rectangle may cover the taskbar in full-screen mode).
fn region_monitor(inner: &Inner) -> Region {
    let centre = POINT {
        x: inner.region.x + inner.region.width as i32 / 2,
        y: inner.region.y + inner.region.height as i32 / 2,
    };
    monitor_areas_at(centre).0
}

fn read_dark_mode() -> bool {
    unsafe {
        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value = wide("AppsUseLightTheme");
        let mut data: u32 = 1;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut c_void),
            Some(&mut size),
        );
        status.is_ok() && data == 0
    }
}

fn read_high_contrast() -> bool {
    unsafe {
        let mut hc = HIGHCONTRASTW {
            cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some(&mut hc as *mut HIGHCONTRASTW as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && hc.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0
    }
}

fn read_accent() -> COLORREF {
    unsafe {
        let mut argb: u32 = 0;
        let mut opaque = BOOL(0);
        if DwmGetColorizationColor(&mut argb, &mut opaque).is_ok() && argb != 0 {
            // 0xAARRGGBB -> COLORREF 0x00BBGGRR.
            return rgb(
                ((argb >> 16) & 0xFF) as u8,
                ((argb >> 8) & 0xFF) as u8,
                (argb & 0xFF) as u8,
            );
        }
    }
    rgb(0, 120, 212)
}

struct Palette {
    surface: COLORREF,
    hover: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    separator: COLORREF,
    outline: COLORREF,
    /// Toolbar edge while it has keyboard focus: a strengthened
    /// neutral outline, never the system accent. The toolbar
    /// takes focus on every click, so an accent-coloured focus
    /// ring reads as a permanent blue edge around it (beta.3
    /// hardware photo); focus stays visible as a darker/lighter
    /// grey edge instead. In high-contrast mode this is the
    /// same system colour as `outline`, so colour alone cannot
    /// show focus there — `paint_toolbar` adds a thicker inset
    /// ring in this colour instead.
    focus_outline: COLORREF,
}

fn palette(inner: &Inner) -> Palette {
    if inner.high_contrast {
        unsafe {
            return Palette {
                surface: COLORREF(GetSysColor(COLOR_WINDOW)),
                hover: COLORREF(GetSysColor(COLOR_HIGHLIGHT)),
                text: COLORREF(GetSysColor(COLOR_WINDOWTEXT)),
                muted: COLORREF(GetSysColor(COLOR_GRAYTEXT)),
                separator: COLORREF(GetSysColor(COLOR_WINDOWTEXT)),
                outline: COLORREF(GetSysColor(COLOR_WINDOWTEXT)),
                focus_outline: COLORREF(GetSysColor(COLOR_WINDOWTEXT)),
            };
        }
    }
    if inner.dark {
        Palette {
            surface: rgb(43, 43, 43),
            hover: rgb(61, 61, 61),
            text: rgb(255, 255, 255),
            muted: rgb(184, 184, 184),
            separator: rgb(69, 69, 69),
            outline: rgb(80, 80, 80),
            focus_outline: rgb(128, 128, 128),
        }
    } else {
        Palette {
            surface: rgb(243, 243, 243),
            hover: rgb(232, 232, 232),
            text: rgb(27, 27, 27),
            muted: rgb(93, 93, 93),
            separator: rgb(214, 214, 214),
            outline: rgb(200, 200, 200),
            focus_outline: rgb(140, 140, 140),
        }
    }
}

fn refresh_theme(inner: &mut Inner) {
    inner.dark = read_dark_mode();
    inner.high_contrast = read_high_contrast();
    inner.accent = read_accent();
    apply_toolbar_alpha(inner);
}

/// Acrylic approximation: uniform layered alpha. Opaque in
/// high-contrast mode.
fn apply_toolbar_alpha(inner: &Inner) {
    if inner.hwnd_toolbar.0.is_null() {
        return;
    }
    let alpha = if inner.high_contrast { 255 } else { 242 };
    unsafe {
        let _ = SetLayeredWindowAttributes(inner.hwnd_toolbar, COLORREF(0), alpha, LWA_ALPHA);
    }
}

// ---------------------------------------------------------------------------
// Drawing helpers
// ---------------------------------------------------------------------------

fn fill_rect(hdc: HDC, rect: RECT, colour: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(colour);
        FillRect(hdc, &rect, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn rounded_fill(hdc: HDC, rect: RECT, radius: i32, fill: COLORREF, outline: Option<COLORREF>) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, outline.unwrap_or(fill));
        let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius * 2,
            radius * 2,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

/// Rounded rectangle outline only (no fill), with an explicit
/// pen width — the high-contrast focus ring, where the focus
/// colour equals the unfocused outline colour and the
/// distinction has to come from thickness and inset instead.
fn rounded_outline(hdc: HDC, rect: RECT, radius: i32, colour: COLORREF, pen_width: i32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, pen_width, colour);
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let null_brush = HBRUSH(GetStockObject(NULL_BRUSH).0);
        let old_brush = SelectObject(hdc, HGDIOBJ(null_brush.0));
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius * 2,
            radius * 2,
        );
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn make_font(height: i32, bold: bool) -> HFONT {
    unsafe {
        // Segoe UI Variable where present; GDI substitutes the
        // closest face otherwise.
        let face = wide("Segoe UI Variable Text");
        CreateFontW(
            -height.abs().max(8),
            0,
            0,
            0,
            if bold { 600 } else { 400 },
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

fn draw_text_in(
    hdc: HDC,
    rect: RECT,
    text: &str,
    colour: COLORREF,
    height: i32,
    bold: bool,
    centred: bool,
) {
    unsafe {
        let font = make_font(height, bold);
        let old = SelectObject(hdc, HGDIOBJ(font.0));
        SetTextColor(hdc, colour);
        SetBkMode(hdc, TRANSPARENT);
        let mut wide_text: Vec<u16> = text.encode_utf16().collect();
        let mut rect = rect;
        let format = if centred {
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
        } else {
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
        };
        DrawTextW(hdc, &mut wide_text, &mut rect, format);
        SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

fn region_rect(region: Region) -> RECT {
    RECT {
        left: region.x,
        top: region.y,
        right: region.x + region.width as i32,
        bottom: region.y + region.height as i32,
    }
}

/// Dotted dual-contrast border just outside `bounds` (client
/// coordinates): alternating dots stay visible on light and dark
/// content, and sit outside the recorded area. High-contrast
/// mode gets a solid dual line instead.
fn draw_dotted_border(
    hdc: HDC,
    bounds: RECT,
    m: FrameMetrics,
    colour_a: COLORREF,
    colour_b: COLORREF,
    solid: bool,
) {
    if solid {
        unsafe {
            for (inset, colour) in [(3, colour_b), (1, colour_a)] {
                let pen = CreatePen(PS_SOLID, 2, colour);
                let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
                let null_brush = HBRUSH(GetStockObject(NULL_BRUSH).0);
                let old_brush = SelectObject(hdc, HGDIOBJ(null_brush.0));
                let _ = Rectangle(
                    hdc,
                    bounds.left - inset,
                    bounds.top - inset,
                    bounds.right + inset,
                    bounds.bottom + inset,
                );
                SelectObject(hdc, old_pen);
                SelectObject(hdc, old_brush);
                let _ = DeleteObject(HGDIOBJ(pen.0));
            }
        }
        return;
    }
    let dot = m.scaled(3.0).max(2);
    let step = m.scaled(7.0).max(dot + 2);
    let offset = dot + 1;
    let mut index = 0usize;
    let dot_at = |x: i32, y: i32, index: &mut usize| {
        let colour = if *index % 2 == 0 { colour_a } else { colour_b };
        fill_rect(
            hdc,
            RECT {
                left: x,
                top: y,
                right: x + dot,
                bottom: y + dot,
            },
            colour,
        );
        *index += 1;
    };
    let mut x = bounds.left - offset;
    while x < bounds.right {
        dot_at(x, bounds.top - offset, &mut index);
        dot_at(x, bounds.bottom + 1, &mut index);
        x += step;
    }
    let mut y = bounds.top;
    while y < bounds.bottom {
        dot_at(bounds.left - offset, y, &mut index);
        dot_at(bounds.right + 1, y, &mut index);
        y += step;
    }
}

fn draw_pill(hdc: HDC, rect: Region, fill: COLORREF, text: &str, m: FrameMetrics) {
    let rect = region_rect(rect);
    rounded_fill(hdc, rect, (rect.bottom - rect.top) / 2, fill, None);
    draw_text_in(
        hdc,
        rect,
        text,
        rgb(255, 255, 255),
        m.scaled(13.0),
        true,
        true,
    );
}

fn border_colours(inner: &Inner) -> (COLORREF, COLORREF) {
    match inner.state {
        FrameState::Recording | FrameState::Countdown => (RECORD_RED, rgb(255, 255, 255)),
        FrameState::Paused => (PAUSED_AMBER, rgb(0, 0, 0)),
        _ => (rgb(0, 0, 0), rgb(255, 255, 255)),
    }
}

// ---------------------------------------------------------------------------
// Window shape / synchronisation
// ---------------------------------------------------------------------------

fn rgn_rect(rect: RECT) -> HRGN {
    unsafe { CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom) }
}

fn rgn_combine(dest: HRGN, other: HRGN, mode: RGN_COMBINE_MODE) {
    unsafe {
        CombineRgn(dest, dest, other, mode);
        let _ = DeleteObject(HGDIOBJ(other.0));
    }
}

/// Hollow selection shape: border ring + handle hit targets +
/// tag/readout pill; the interior hole is exactly the region.
fn apply_selection_shape(inner: &Inner) {
    let m = inner.metrics;
    let window = window_rect(inner.region, m);
    let shape = rgn_rect(RECT {
        left: 0,
        top: 0,
        right: window.width as i32,
        bottom: window.height as i32,
    });
    let hole = rgn_rect(RECT {
        left: m.border,
        top: m.border,
        right: m.border + inner.region.width as i32,
        bottom: m.border + inner.region.height as i32,
    });
    rgn_combine(shape, hole, RGN_DIFF);
    for (_, rect) in handle_hit_rects(inner.region, m) {
        rgn_combine(shape, rgn_rect(region_rect(rect)), RGN_OR);
    }
    let pill = match inner.state {
        FrameState::Idle => Some(size_readout_rect(inner.region, m)),
        FrameState::Encoding => None,
        _ => Some(elapsed_tag_rect(inner.region, m)),
    };
    if let Some(pill) = pill {
        rgn_combine(shape, rgn_rect(region_rect(pill)), RGN_OR);
    }
    unsafe {
        // System owns `shape` after SetWindowRgn.
        SetWindowRgn(inner.hwnd_selection, shape, true);
    }
}

fn selection_should_show(inner: &Inner) -> bool {
    inner.shown
        && inner.has_region
        && inner.selection_visible
        && inner.state != FrameState::Encoding
        && inner.overlay.is_none()
}

fn sync_selection(inner: &mut Inner) {
    if inner.hwnd_selection.0.is_null() {
        return;
    }
    let window = window_rect(inner.region, inner.metrics);
    unsafe {
        let _ = SetWindowPos(
            inner.hwnd_selection,
            HWND_TOPMOST,
            window.x,
            window.y,
            window.width as i32,
            window.height as i32,
            SWP_NOACTIVATE,
        );
        if selection_should_show(inner) {
            let _ = ShowWindow(inner.hwnd_selection, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindow(inner.hwnd_selection, SW_HIDE);
        }
    }
    apply_selection_shape(inner);
    refresh_selection_tooltip(inner);
    if selection_should_show(inner) {
        render_selection(inner);
    }
}

/// Custom-entry strip layout (toolbar client coordinates):
/// width edit, height edit, Apply and Cancel buttons.
fn custom_entry_layout(inner: &Inner) -> (Region, Region, Region, Region) {
    let m = inner.toolbar_metrics;
    let top = toolbar_top_strip_height(m, inner.toast.is_some(), inner.welcome) + m.toolbar;
    // Fitted into the toolbar window width: a toolbar shrunk
    // to a narrow work area shrinks this strip with it, so
    // Apply/Cancel stay inside the window and reachable.
    let [width_edit, height_edit, apply, cancel] =
        custom_entry_layout_fitted(m, top, inner.toolbar_size().0);
    (width_edit, height_edit, apply, cancel)
}

/// Welcome strip buttons (toolbar client coordinates):
/// don't-show-again checkbox and dismiss button.
fn welcome_layout(inner: &Inner) -> (Region, Region) {
    let m = inner.toolbar_metrics;
    let toast_h = if inner.toast.is_some() {
        m.scaled(38.0)
    } else {
        0
    };
    // Fitted into the toolbar window width, so the checkbox
    // and dismiss button cannot overlap on a narrow fitted
    // toolbar.
    welcome_layout_fitted(m, toast_h, inner.toolbar_size().0)
}

fn sync_toolbar(inner: &mut Inner) {
    if inner.hwnd_toolbar.0.is_null() {
        return;
    }
    // Strips above the row grow the window upward so the row
    // stays put; the custom strip below grows it downward.
    // The window position is derived from the intended row on
    // every sync and only the placed position is clamped into
    // the work area, so a toast clamped at the top edge pushes
    // the displayed row down temporarily without moving the
    // intended row it returns to when the toast expires.
    // The owning work area is the tracked anchor, not the
    // window centre or size: morphing between narrow
    // (countdown) and wide (idle) widths, or rescaling on a
    // mixed-DPI monitor, must not move the computed centre
    // across a monitor boundary and bounce the toolbar
    // between work areas. That matters most when the toolbar
    // is wider than the anchor monitor (centred on it, spill
    // split both sides): re-deriving the anchor from the
    // displayed window could flip to a neighbour. Dragging
    // still crosses monitors — it moves the anchor to the
    // destination monitor. The anchor is re-derived from the
    // row only when it no longer matches an enumerated work
    // area (launch, monitor removed, taskbar resized).
    let work_areas = monitor_work_areas();
    let anchor = match inner.toolbar_anchor_work {
        Some(work) if work_areas.contains(&work) => Some(work),
        _ => select_toolbar_work_area(inner.toolbar_row, &work_areas),
    };
    inner.toolbar_anchor_work = anchor;
    // Fit the row into the anchor work area before sizing: a
    // row wider than its monitor shrinks uniformly so every
    // control (Mode included) stays on that monitor instead
    // of spilling off both sides when centred.
    inner.toolbar_fit_width = anchor.map(|work| work.width as i32);
    let (width, height) = inner.toolbar_size();
    inner.toolbar_pos = place_toolbar(
        inner.toolbar_row,
        inner.toolbar_metrics,
        inner.toast.is_some(),
        inner.welcome,
        (width, height),
        anchor.as_slice(),
    )
    .unwrap_or_else(|| {
        // Enumeration returned nothing (should not happen):
        // fall back to the monitor nearest the row anchor.
        let anchor = POINT {
            x: inner.toolbar_row.0,
            y: inner.toolbar_row.1,
        };
        clamp_toolbar_position(
            toolbar_window_position(
                inner.toolbar_row,
                inner.toolbar_metrics,
                inner.toast.is_some(),
                inner.welcome,
            ),
            (width, height),
            monitor_areas_at(anchor).1,
        )
    });
    unsafe {
        let _ = SetWindowPos(
            inner.hwnd_toolbar,
            HWND_TOPMOST,
            inner.toolbar_pos.0,
            inner.toolbar_pos.1,
            width,
            height,
            SWP_NOACTIVATE,
        );
        // Rounded corners, 8 px radius at 96 DPI.
        let radius = inner.toolbar_metrics.scaled(8.0);
        let shape = CreateRoundRectRgn(0, 0, width + 1, height + 1, radius * 2, radius * 2);
        SetWindowRgn(inner.hwnd_toolbar, shape, true);
        // Custom-entry edits.
        let (width_edit, height_edit, _, _) = custom_entry_layout(inner);
        for (edit, rect) in [
            (inner.edit_width, width_edit),
            (inner.edit_height, height_edit),
        ] {
            if edit.0.is_null() {
                continue;
            }
            let _ = MoveWindow(
                edit,
                rect.x,
                rect.y,
                rect.width as i32,
                rect.height as i32,
                true,
            );
            let _ = ShowWindow(edit, if inner.custom_entry { SW_SHOW } else { SW_HIDE });
        }
        let _ = InvalidateRect(inner.hwnd_toolbar, None, true);
    }
    refresh_toolbar_tooltips(inner);
}

fn sync_overlay(inner: &mut Inner) {
    if inner.hwnd_overlay.0.is_null() {
        return;
    }
    let Some(overlay) = &inner.overlay else {
        unsafe {
            let _ = ShowWindow(inner.hwnd_overlay, SW_HIDE);
        }
        return;
    };
    if !inner.shown {
        unsafe {
            let _ = ShowWindow(inner.hwnd_overlay, SW_HIDE);
        }
        return;
    }
    let monitor = overlay.monitor;
    unsafe {
        let _ = SetWindowPos(
            inner.hwnd_overlay,
            HWND_TOPMOST,
            monitor.x,
            monitor.y,
            monitor.width as i32,
            monitor.height as i32,
            SWP_NOACTIVATE,
        );
        // No shape cut-out: per-pixel alpha makes the drag/hover
        // rectangle nearly transparent while keeping it
        // hit-testable, so hover and clicks keep reaching the
        // overlay instead of the window underneath.
        SetWindowRgn(inner.hwnd_overlay, HRGN::default(), true);
        let _ = ShowWindow(inner.hwnd_overlay, SW_SHOWNOACTIVATE);
    }
    render_overlay(inner);
}

fn sync_all(inner: &mut Inner) {
    sync_selection(inner);
    sync_overlay(inner);
    sync_toolbar(inner);
    // Toolbar stays above the overlay.
    unsafe {
        let _ = SetWindowPos(
            inner.hwnd_toolbar,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn show_shell(inner: &mut Inner) {
    inner.shown = true;
    if !inner.has_region && inner.overlay.is_none() && inner.state == FrameState::Idle {
        // Startup with no restored region: dimmed drag-select.
        start_overlay(inner, OverlayPurpose::DragSelect, inner.settings.mode);
    }
    sync_all(inner);
    unsafe {
        let _ = ShowWindow(inner.hwnd_toolbar, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            inner.hwnd_toolbar,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

// ---------------------------------------------------------------------------
// Tooltips
// ---------------------------------------------------------------------------

fn tooltip_tool(hwnd: HWND, id: usize, rect: RECT, text: *mut u16) -> TTTOOLINFOW {
    TTTOOLINFOW {
        cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_SUBCLASS,
        hwnd,
        uId: id,
        rect,
        lpszText: PWSTR(text),
        ..Default::default()
    }
}

fn refresh_toolbar_tooltips(inner: &mut Inner) {
    if inner.tooltip_toolbar.0.is_null() {
        return;
    }
    // Skip rebuilds when nothing tooltip-relevant changed
    // (sync runs on every drag mouse-move).
    let layout = inner.layout();
    let top = toolbar_top_strip_height(inner.toolbar_metrics, inner.toast.is_some(), inner.welcome);
    let signature: Vec<String> = layout
        .items
        .iter()
        .map(|item| {
            format!(
                "{:?}:{}:{}:{}:{}:{}",
                item.control, item.rect.x, item.rect.y, item.rect.width, top, item.tooltip
            )
        })
        .collect();
    if signature == inner.tooltip_signature {
        return;
    }
    inner.tooltip_signature = signature;
    unsafe {
        for id in inner.tooltip_tool_ids.drain(..) {
            let mut tool = tooltip_tool(
                inner.hwnd_toolbar,
                id,
                RECT::default(),
                std::ptr::null_mut(),
            );
            SendMessageW(
                inner.tooltip_toolbar,
                TTM_DELTOOLW,
                WPARAM(0),
                LPARAM(&mut tool as *mut TTTOOLINFOW as isize),
            );
        }
    }
    let layout = inner.layout();
    let top = toolbar_top_strip_height(inner.toolbar_metrics, inner.toast.is_some(), inner.welcome);
    inner.tooltip_texts = layout
        .items
        .iter()
        .map(|item| wide(&item.tooltip))
        .collect();
    inner.tooltip_tool_ids = (1..=layout.items.len()).collect();
    unsafe {
        for (index, item) in layout.items.iter().enumerate() {
            let rect = RECT {
                left: item.rect.x,
                top: item.rect.y + top,
                right: item.rect.x + item.rect.width as i32,
                bottom: item.rect.y + top + item.rect.height as i32,
            };
            let mut tool = tooltip_tool(
                inner.hwnd_toolbar,
                index + 1,
                rect,
                inner.tooltip_texts[index].as_mut_ptr(),
            );
            SendMessageW(
                inner.tooltip_toolbar,
                TTM_ADDTOOLW,
                WPARAM(0),
                LPARAM(&mut tool as *mut TTTOOLINFOW as isize),
            );
        }
    }
}

fn refresh_selection_tooltip(inner: &mut Inner) {
    if inner.tooltip_selection.0.is_null() {
        return;
    }
    if inner.selection_tooltip_text.is_empty() {
        inner.selection_tooltip_text = wide("Drag the border to move; drag a handle to resize");
    }
    let window = window_rect(inner.region, inner.metrics);
    unsafe {
        let mut tool = tooltip_tool(
            inner.hwnd_selection,
            1,
            RECT::default(),
            std::ptr::null_mut(),
        );
        SendMessageW(
            inner.tooltip_selection,
            TTM_DELTOOLW,
            WPARAM(0),
            LPARAM(&mut tool as *mut TTTOOLINFOW as isize),
        );
        let mut tool = tooltip_tool(
            inner.hwnd_selection,
            1,
            RECT {
                left: 0,
                top: 0,
                right: window.width as i32,
                bottom: window.height as i32,
            },
            inner.selection_tooltip_text.as_mut_ptr(),
        );
        SendMessageW(
            inner.tooltip_selection,
            TTM_ADDTOOLW,
            WPARAM(0),
            LPARAM(&mut tool as *mut TTTOOLINFOW as isize),
        );
    }
}

fn update_selection_tooltip(inner: &mut Inner, text: &str) {
    if inner.tooltip_selection.0.is_null() {
        return;
    }
    let new_text = wide(text);
    if new_text == inner.selection_tooltip_text {
        return;
    }
    inner.selection_tooltip_text = new_text;
    unsafe {
        let mut tool = tooltip_tool(
            inner.hwnd_selection,
            1,
            RECT::default(),
            inner.selection_tooltip_text.as_mut_ptr(),
        );
        SendMessageW(
            inner.tooltip_selection,
            TTM_UPDATETIPTEXTW,
            WPARAM(0),
            LPARAM(&mut tool as *mut TTTOOLINFOW as isize),
        );
    }
}

// ---------------------------------------------------------------------------
// Overlay lifecycle, window picking, actions
// ---------------------------------------------------------------------------

fn repaint(inner: &mut Inner) {
    if selection_should_show(inner) {
        render_selection(inner);
    }
    if inner.overlay.is_some() && inner.shown {
        render_overlay(inner);
    }
    unsafe {
        if !inner.hwnd_toolbar.0.is_null() {
            let _ = InvalidateRect(inner.hwnd_toolbar, None, true);
        }
    }
}

fn destroy_shell(inner: &mut Inner) {
    if inner.destroyed {
        return;
    }
    inner.destroyed = true;
    // Disarm the delayed-start countdown with the shell:
    // killing its timer only stops wakeups, so without this a
    // later `poll_countdown` past the deadline would still
    // emit `Record` from the closed shell.
    inner.countdown.cancel();
    inner.display.countdown_secs = None;
    if inner.state == FrameState::Countdown {
        inner.state = FrameState::Idle;
    }
    unsafe {
        let _ = KillTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN);
        let _ = KillTimer(inner.hwnd_toolbar, TIMER_TOAST);
        let _ = KillTimer(inner.hwnd_overlay, TIMER_WINDOW_PICK);
        for hwnd in [inner.hwnd_overlay, inner.hwnd_toolbar, inner.hwnd_selection] {
            if !hwnd.0.is_null() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
    if let Some(surface) = &mut inner.selection_surface {
        surface.dispose();
    }
    if let Some(surface) = &mut inner.overlay_surface {
        surface.dispose();
    }
}

/// `previous_mode` is the mode active before the caller changed
/// it for this selection, so Esc restores that mode rather than
/// the newly chosen one. Replacing an active overlay keeps its
/// original restoration snapshot for the same reason.
fn start_overlay(inner: &mut Inner, purpose: OverlayPurpose, previous_mode: CaptureMode) {
    if inner.state != FrameState::Idle || inner.hwnd_overlay.0.is_null() {
        return;
    }
    let monitor = region_monitor(inner);
    let (previous_region, previous_mode, had_region) = match &inner.overlay {
        Some(existing) => (
            existing.previous_region,
            existing.previous_mode,
            existing.had_region,
        ),
        None => (inner.region, previous_mode, inner.has_region),
    };
    inner.overlay = Some(Overlay {
        purpose,
        monitor,
        start: None,
        current: (monitor.x, monitor.y),
        hover: None,
        previous_region,
        previous_mode,
        had_region,
    });
    inner.custom_entry = false;
    sync_all(inner);
    unsafe {
        // Keyboard (Esc) needs focus during selection; the
        // previous foreground window is restored afterwards.
        let _ = SetForegroundWindow(inner.hwnd_overlay);
        let _ = SetFocus(inner.hwnd_overlay);
        if purpose == OverlayPurpose::WindowPick {
            SetTimer(inner.hwnd_overlay, TIMER_WINDOW_PICK, 60, None);
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            update_window_hover(inner, (cursor.x, cursor.y));
        }
    }
}

fn close_overlay(inner: &mut Inner) {
    inner.overlay = None;
    if let Some(surface) = &mut inner.overlay_surface {
        surface.dispose();
    }
    unsafe {
        let _ = KillTimer(inner.hwnd_overlay, TIMER_WINDOW_PICK);
        let _ = ShowWindow(inner.hwnd_overlay, SW_HIDE);
    }
    sync_all(inner);
}

fn cancel_overlay(inner: &mut Inner) {
    let Some(overlay) = inner.overlay.take() else {
        return;
    };
    if let Some(surface) = &mut inner.overlay_surface {
        surface.dispose();
    }
    unsafe {
        let _ = KillTimer(inner.hwnd_overlay, TIMER_WINDOW_PICK);
        let _ = ShowWindow(inner.hwnd_overlay, SW_HIDE);
    }
    if !overlay.had_region {
        // Esc at startup with nothing selected exits cleanly.
        inner.intent(FrameIntent::Close);
        destroy_shell(inner);
        return;
    }
    inner.region = overlay.previous_region;
    if inner.settings.mode != overlay.previous_mode {
        inner.settings.mode = overlay.previous_mode;
        inner.emit(FrameIntent::ModeChanged(overlay.previous_mode));
    }
    inner.emit(FrameIntent::SelectionCancelled);
    sync_all(inner);
}

fn finish_selection(inner: &mut Inner, region: Region) {
    let monitor = inner
        .overlay
        .as_ref()
        .map(|overlay| overlay.monitor)
        .unwrap_or_else(|| region_monitor(inner));
    inner.region = clamp_region(region, monitor);
    inner.has_region = true;
    close_overlay(inner);
    inner.emit(FrameIntent::RegionChanged);
    sync_all(inner);
}

struct EnumContext {
    candidates: Vec<Region>,
    exclude: [HWND; 3],
    monitor: Region,
}

extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut EnumContext);
        if ctx.exclude.contains(&hwnd)
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return BOOL(1);
        }
        // Skip shell surfaces and tool windows.
        let mut class_buf = [0u16; 64];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        let class = String::from_utf16_lossy(&class_buf[..class_len.max(0) as usize]);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex_style & WS_EX_TOOLWINDOW.0 != 0 && ex_style & WS_EX_APPWINDOW.0 == 0 {
            return BOOL(1);
        }
        if GetWindowTextLengthW(hwnd) == 0 {
            return BOOL(1);
        }
        // Cloaked windows (e.g. on another virtual desktop).
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }
        // Extended frame bounds exclude the drop shadow.
        let mut rect = RECT::default();
        let bounds_ok = DwmGetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            || GetWindowRect(hwnd, &mut rect).is_ok();
        if !bounds_ok {
            return BOOL(1);
        }
        let bounds = Region::new(
            rect.left,
            rect.top,
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
        );
        // Intersect with the overlay monitor before the size
        // filter: a partially off-screen window is a candidate
        // for its visible part only, and a visible sliver too
        // small to pick is rejected even if the whole window is
        // large. Fully visible windows are unchanged.
        let Some(region) = intersect_region(bounds, ctx.monitor) else {
            return BOOL(1);
        };
        if region.width < 80 || region.height < 40 {
            return BOOL(1);
        }
        ctx.candidates.push(region);
        BOOL(1)
    }
}

fn window_candidates(inner: &Inner, monitor: Region) -> Vec<Region> {
    let mut ctx = EnumContext {
        candidates: Vec::new(),
        exclude: [inner.hwnd_selection, inner.hwnd_toolbar, inner.hwnd_overlay],
        monitor,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_proc),
            LPARAM(&mut ctx as *mut EnumContext as isize),
        );
    }
    ctx.candidates
}

fn update_window_hover(inner: &mut Inner, point: (i32, i32)) {
    let Some(overlay) = &inner.overlay else {
        return;
    };
    if overlay.purpose != OverlayPurpose::WindowPick {
        return;
    }
    let monitor = overlay.monitor;
    let candidates = window_candidates(inner, monitor);
    let hover = pick_window_candidate(point, &candidates).map(|index| candidates[index]);
    if let Some(overlay) = &mut inner.overlay {
        overlay.current = point;
        if overlay.hover != hover {
            overlay.hover = hover;
            sync_overlay(inner);
        }
    }
}

fn apply_state(inner: &mut Inner, state: FrameState) {
    if countdown_survives_state_push(inner.state, state, inner.countdown.is_active()) {
        // The countdown is frame-local and emitted nothing, so
        // the app is still Idle throughout it: an Idle push
        // landing now is stale/uninformed (show/re-show settle,
        // delayed answer) and must not cancel the countdown or
        // kill its timer. Informed states (Recording/Encoding/…)
        // still supersede below; user cancel is toolbar
        // Cancel/Esc, which settle locally.
        return;
    }
    inner.state = state;
    if state != FrameState::Countdown {
        // No stale countdown: invalidate and kill the timer on
        // every transition out of (or past) Countdown, not just
        // into Idle, so a late tick cannot start a take unasked
        // (e.g. Encoding pushed during the countdown).
        inner.countdown.cancel();
        inner.display.countdown_secs = None;
        unsafe {
            let _ = KillTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN);
        }
    }
    if state == FrameState::Idle {
        inner.display.elapsed_secs = 0;
        inner.display.size_estimate = None;
        inner.display.encoding_progress = None;
    }
    if state == FrameState::Encoding {
        if let Some(surface) = &mut inner.selection_surface {
            surface.dispose();
        }
    }
    if state != FrameState::Idle && inner.overlay.is_some() {
        // Selection is idle-only: a take started elsewhere (e.g.
        // hotkey) while the drag-select / window-pick overlay is
        // up must not leave the dim overlay over the recording.
        // Close it without cancel semantics (no region/mode
        // restore, no SelectionCancelled): the app has already
        // settled the state. Idle keeps the overlay, and the
        // native Record path still refuses while it is up.
        // close_overlay syncs the shell itself.
        close_overlay(inner);
    } else {
        sync_all(inner);
    }
}

fn show_toast_inner(inner: &mut Inner, message: String) {
    inner.toast = Some(message);
    unsafe {
        SetTimer(inner.hwnd_toolbar, TIMER_TOAST, 4000, None);
    }
    sync_toolbar(inner);
}

fn start_record(inner: &mut Inner) {
    if inner.state != FrameState::Idle || inner.overlay.is_some() || !inner.has_region {
        return;
    }
    // Dimensions lock for the take (countdown included): close
    // the custom-size strip and end any resize gesture so neither
    // can commit a new size mid-take. A move drag may continue.
    inner.custom_entry = false;
    if matches!(
        inner.selection_drag,
        Some(Drag {
            mode: DragMode::Resize(_),
            ..
        })
    ) {
        inner.selection_drag = None;
        unsafe {
            let _ = ReleaseCapture();
        }
    }
    let delay = normalise_delay(inner.settings.delay_secs);
    if delay > 0 {
        inner.state = FrameState::Countdown;
        // Deadline-driven, not tick-counted: the timer below
        // is only a wakeup, and the message loop also wakes by
        // the deadline (`Inner::countdown_wait_ms`), so lost,
        // coalesced or starved `WM_TIMER` delivery cannot
        // stall the countdown on its first second.
        inner.countdown.start_at(delay, inner.now_ms());
        inner.display.countdown_secs = inner.countdown.remaining();
        unsafe {
            // 250 ms wakeups; `countdown_poll` decides from
            // the deadline whether anything changed. A failed
            // SetTimer is not fatal: the loop timeout still
            // drives the poll.
            let _ = SetTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN, 250, None);
        }
        sync_all(inner);
    } else {
        inner.intent(FrameIntent::Record);
        sync_all(inner);
    }
}

fn cancel_countdown(inner: &mut Inner) {
    if inner.state != FrameState::Countdown {
        return;
    }
    unsafe {
        let _ = KillTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN);
    }
    inner.countdown.cancel();
    inner.display.countdown_secs = None;
    // Settle Idle locally and emit nothing. The countdown is
    // frame-local (its start emitted nothing either), so the
    // app has nothing to undo; emitting Cancel would invite a
    // delayed Idle answer from the app that could arrive after
    // the user started a new countdown and kill it.
    inner.state = FrameState::Idle;
    sync_all(inner);
}

/// Poll the countdown deadline. Called from the `WM_TIMER`
/// wakeup and from the message loop (on its wait timeout and
/// after each dispatched batch), so progression never depends
/// on any single wakeup being delivered.
fn countdown_poll(inner: &mut Inner) {
    if inner.destroyed {
        // Poll after the shell closed (host pump outliving it,
        // queued wakeup): emit nothing and stay disarmed,
        // even past the deadline. `destroy_shell` already
        // disarms; this guards paths that mark the shell
        // destroyed without going through it.
        inner.countdown.cancel();
        inner.display.countdown_secs = None;
        return;
    }
    match inner
        .countdown
        .poll_unless_destroyed(inner.state, inner.destroyed, inner.now_ms())
    {
        Some(CountdownTick::Remaining(next)) => {
            inner.display.countdown_secs = Some(next);
            sync_toolbar(inner);
            repaint(inner);
        }
        Some(CountdownTick::Start) => {
            unsafe {
                let _ = KillTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN);
            }
            inner.display.countdown_secs = None;
            inner.state = FrameState::Idle;
            inner.intent(FrameIntent::Record);
            sync_all(inner);
        }
        None if !inner.countdown.is_active() => {
            // Stale wakeup after the countdown was cancelled,
            // superseded or finished: disarm, never start a
            // take from it, and repaint — if the morph still
            // reads Countdown with no live timer behind it,
            // settle Idle rather than leaving "Recording in
            // N…" on screen forever.
            unsafe {
                let _ = KillTimer(inner.hwnd_toolbar, TIMER_COUNTDOWN);
            }
            inner.display.countdown_secs = None;
            if inner.state == FrameState::Countdown {
                inner.state = FrameState::Idle;
            }
            sync_all(inner);
        }
        None => {
            // Live countdown, displayed second unchanged yet.
        }
    }
}

fn apply_preset_choice(inner: &mut Inner, width: u32, height: u32) {
    if inner.state.resize_locked() {
        return;
    }
    let monitor = region_monitor(inner);
    inner.region = apply_preset(inner.region, (width, height), monitor);
    inner.has_region = true;
    // Committing a size also finishes any active selection
    // overlay (e.g. a preset chosen at first launch), otherwise
    // Record would silently refuse while the overlay is up.
    if inner.overlay.is_some() {
        close_overlay(inner);
    }
    inner.emit(FrameIntent::PresetChanged { width, height });
    inner.emit(FrameIntent::RegionChanged);
    sync_all(inner);
}

fn read_edit(edit: HWND) -> Option<u32> {
    unsafe {
        let mut buf = [0u16; 16];
        let len = GetWindowTextW(edit, &mut buf);
        if len <= 0 {
            return None;
        }
        String::from_utf16_lossy(&buf[..len as usize])
            .trim()
            .parse()
            .ok()
    }
}

fn apply_custom_entry(inner: &mut Inner) {
    if inner.state.resize_locked() {
        // Strip survived into a take (or countdown): close it
        // without committing the entered size.
        inner.custom_entry = false;
        sync_toolbar(inner);
        unsafe {
            let _ = SetFocus(inner.hwnd_toolbar);
        }
        return;
    }
    let (Some(width), Some(height)) = (read_edit(inner.edit_width), read_edit(inner.edit_height))
    else {
        show_toast_inner(inner, "Enter a width and height in pixels".to_string());
        return;
    };
    inner.custom_entry = false;
    apply_preset_choice(inner, width.max(MIN_REGION.0), height.max(MIN_REGION.1));
    unsafe {
        let _ = SetFocus(inner.hwnd_toolbar);
    }
}

fn open_custom_entry(inner: &mut Inner) {
    inner.custom_entry = true;
    sync_toolbar(inner);
    unsafe {
        for (edit, value) in [
            (inner.edit_width, inner.region.width),
            (inner.edit_height, inner.region.height),
        ] {
            let text = wide(&value.to_string());
            let _ = SetWindowTextW(edit, PCWSTR(text.as_ptr()));
        }
        let _ = SetFocus(inner.edit_width);
        SendMessageW(inner.edit_width, EM_SETSEL, WPARAM(0), LPARAM(-1));
    }
}

/// Native popup menu anchored to a toolbar control; opens above
/// the row unless there is no room. Items are
/// `(id, label, checked)`; id 0 is a separator.
fn show_menu(
    inner: &Inner,
    control: ToolbarControl,
    items: &[(usize, String, bool)],
) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (id, label, checked) in items {
            if *id == 0 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            } else {
                let text = wide(label);
                let flags = if *checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, *id, PCWSTR(text.as_ptr()));
            }
        }
        let layout = inner.layout();
        let item = layout.item(control)?;
        let top =
            toolbar_top_strip_height(inner.toolbar_metrics, inner.toast.is_some(), inner.welcome);
        let x = inner.toolbar_pos.0 + item.rect.x;
        let row_top = inner.toolbar_pos.1 + top;
        let row_bottom = row_top + inner.toolbar_metrics.toolbar;
        let work = monitor_areas_at(POINT { x, y: row_top }).1;
        let menu_height = items.len() as i32 * inner.toolbar_metrics.scaled(28.0);
        let (y, align) = if row_top - menu_height >= work.y {
            (row_top, TPM_BOTTOMALIGN)
        } else {
            (row_bottom, TPM_TOPALIGN)
        };
        let _ = SetForegroundWindow(inner.hwnd_toolbar);
        let chosen = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | align | TPM_RETURNCMD | TPM_RIGHTBUTTON,
            x,
            y,
            0,
            inner.hwnd_toolbar,
            None,
        );
        let _ = PostMessageW(inner.hwnd_toolbar, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if chosen.0 == 0 {
            None
        } else {
            Some(chosen.0 as usize)
        }
    }
}

fn mode_menu(inner: &mut Inner) {
    let modes = [
        CaptureMode::Region,
        CaptureMode::Window,
        CaptureMode::FullScreen,
    ];
    let mut items: Vec<(usize, String, bool)> = modes
        .iter()
        .enumerate()
        .map(|(index, mode)| {
            (
                index + 1,
                mode.label().to_string(),
                *mode == inner.settings.mode,
            )
        })
        .collect();
    items.push((0, String::new(), false));
    items.push((4, "Re-select area…".to_string(), false));
    let Some(chosen) = show_menu(inner, ToolbarControl::Mode, &items) else {
        return;
    };
    // The menu's modal loop can still process messages (a
    // hotkey or app command may have started a take while it
    // was open): mode/region changes are Idle-only, so a
    // choice made before the state moved on must not apply.
    if inner.state != FrameState::Idle {
        return;
    }
    // Captured before any mode mutation below, so Esc in the
    // overlay restores the mode that was active beforehand.
    let previous_mode = inner.settings.mode;
    if chosen == 4 {
        if inner.settings.mode != CaptureMode::Region {
            inner.settings.mode = CaptureMode::Region;
            inner.emit(FrameIntent::ModeChanged(CaptureMode::Region));
        }
        start_overlay(inner, OverlayPurpose::DragSelect, previous_mode);
        return;
    }
    apply_mode(inner, modes[chosen - 1], previous_mode);
}

/// Apply a chosen capture mode (menu choice or M-key cycle):
/// report the change, then start that mode's selection flow.
/// Idle only; callers check.
fn apply_mode(inner: &mut Inner, mode: CaptureMode, previous_mode: CaptureMode) {
    if mode != inner.settings.mode {
        inner.settings.mode = mode;
        inner.emit(FrameIntent::ModeChanged(mode));
    }
    match mode {
        CaptureMode::Region => start_overlay(inner, OverlayPurpose::DragSelect, previous_mode),
        CaptureMode::Window => start_overlay(inner, OverlayPurpose::WindowPick, previous_mode),
        CaptureMode::FullScreen => {
            inner.region = region_monitor(inner);
            inner.has_region = true;
            // Finish any active selection overlay (e.g. chosen
            // at first launch) so Record is not silently refused.
            if inner.overlay.is_some() {
                close_overlay(inner);
            }
            inner.emit(FrameIntent::RegionChanged);
            sync_all(inner);
            if let Some(warning) = fullscreen_warning(inner.region) {
                show_toast_inner(inner, warning.to_string());
            }
        }
    }
}

fn preset_menu(inner: &mut Inner) {
    let mut items: Vec<(usize, String, bool)> = PRESETS
        .iter()
        .enumerate()
        .map(|(index, preset)| {
            (
                index + 1,
                preset_menu_label(*preset),
                inner.region.width == preset.0 && inner.region.height == preset.1,
            )
        })
        .collect();
    items.push((0, String::new(), false));
    items.push((5, "Custom…".to_string(), false));
    match show_menu(inner, ToolbarControl::Preset, &items) {
        Some(5) => open_custom_entry(inner),
        Some(chosen) if (1..=PRESETS.len()).contains(&chosen) => {
            let (width, height) = PRESETS[chosen - 1];
            apply_preset_choice(inner, width, height);
        }
        _ => {}
    }
}

fn fps_menu(inner: &mut Inner) {
    let items: Vec<(usize, String, bool)> = FPS_OPTIONS
        .iter()
        .enumerate()
        .map(|(index, fps)| (index + 1, fps_menu_label(*fps), *fps == inner.settings.fps))
        .collect();
    if let Some(chosen) = show_menu(inner, ToolbarControl::Fps, &items) {
        if let Some(fps) = FPS_OPTIONS.get(chosen - 1) {
            inner.settings.fps = *fps;
            inner.emit(FrameIntent::FpsChanged(*fps));
            sync_toolbar(inner);
        }
    }
}

fn quality_menu(inner: &mut Inner) {
    let qualities = [
        QualityChoice::Small,
        QualityChoice::Balanced,
        QualityChoice::Sharp,
    ];
    let items: Vec<(usize, String, bool)> = qualities
        .iter()
        .enumerate()
        .map(|(index, quality)| {
            (
                index + 1,
                quality_menu_label(*quality, inner.region),
                *quality == inner.settings.quality,
            )
        })
        .collect();
    if let Some(chosen) = show_menu(inner, ToolbarControl::Quality, &items) {
        let quality = qualities[chosen - 1];
        inner.settings.quality = quality;
        inner.emit(FrameIntent::QualityChanged(quality));
        sync_toolbar(inner);
    }
}

fn delay_menu(inner: &mut Inner) {
    let items: Vec<(usize, String, bool)> = DELAY_OPTIONS
        .iter()
        .enumerate()
        .map(|(index, delay)| {
            (
                index + 1,
                delay_menu_label(*delay),
                *delay == inner.settings.delay_secs,
            )
        })
        .collect();
    if let Some(chosen) = show_menu(inner, ToolbarControl::Delay, &items) {
        if let Some(delay) = DELAY_OPTIONS.get(chosen - 1) {
            inner.settings.delay_secs = *delay;
            inner.emit(FrameIntent::DelayChanged(*delay));
            sync_toolbar(inner);
        }
    }
}

fn toolbar_control_clicked(inner: &mut Inner, control: ToolbarControl) {
    match control {
        ToolbarControl::Record => start_record(inner),
        ToolbarControl::Pause => {
            inner.intent(FrameIntent::Pause);
            sync_all(inner);
        }
        ToolbarControl::Resume => {
            inner.intent(FrameIntent::Resume);
            sync_all(inner);
        }
        ToolbarControl::Stop => {
            // Not optimistic: the app answers with Encoding/Idle.
            inner.intent(FrameIntent::Stop);
            sync_all(inner);
        }
        ToolbarControl::Cancel => {
            if inner.state == FrameState::Countdown {
                cancel_countdown(inner);
            } else {
                inner.intent(FrameIntent::Cancel);
                sync_all(inner);
            }
        }
        ToolbarControl::Close => {
            inner.intent(FrameIntent::Close);
            destroy_shell(inner);
        }
        ToolbarControl::Gear => inner.emit(FrameIntent::Gear),
        ToolbarControl::Cursor => {
            if inner.state == FrameState::Idle {
                inner.settings.cursor = !inner.settings.cursor;
                inner.emit(FrameIntent::CursorChanged(inner.settings.cursor));
                sync_toolbar(inner);
            }
        }
        ToolbarControl::Mode => mode_menu(inner),
        ToolbarControl::Preset => preset_menu(inner),
        ToolbarControl::Fps => fps_menu(inner),
        ToolbarControl::Quality => quality_menu(inner),
        ToolbarControl::Delay => delay_menu(inner),
        _ => {}
    }
}

fn apply_command(inner: &mut Inner, command: Command) {
    match command {
        Command::Show { settings } => {
            show_shell(inner);
            if settings {
                inner.emit(FrameIntent::OpenSettings);
            }
        }
        Command::SetState(state) => apply_state(inner, state),
        Command::SetToolbarState(state) => apply_state(inner, state.into()),
        Command::SetRegionSize(width, height) => {
            if !inner.state.resize_locked() && width > 0 && height > 0 {
                apply_preset_choice(inner, width, height);
            }
        }
        Command::Close => destroy_shell(inner),
        Command::SetRegion(region) => {
            if inner.overlay.is_some() {
                close_overlay(inner);
            }
            let centre = POINT {
                x: region.x + region.width as i32 / 2,
                y: region.y + region.height as i32 / 2,
            };
            inner.region = clamp_region(region, monitor_areas_at(centre).0);
            inner.has_region = true;
            inner.emit(FrameIntent::RegionChanged);
            sync_all(inner);
        }
        Command::SetSettings(settings) => {
            inner.settings = settings.normalised();
            sync_toolbar(inner);
        }
        Command::SetElapsed(secs) => {
            inner.display.elapsed_secs = secs;
            repaint(inner);
        }
        Command::SetSizeEstimate(bytes) => {
            inner.display.size_estimate = bytes;
            repaint(inner);
        }
        Command::SetEncodingProgress(progress) => {
            inner.display.encoding_progress = progress.map(|p| p.clamp(0.0, 1.0));
            repaint(inner);
        }
        Command::Toast(message) => show_toast_inner(inner, message),
        Command::Welcome(show) => {
            inner.welcome = show;
            if show {
                inner.welcome_dont_show = false;
            }
            sync_toolbar(inner);
        }
        Command::SelectionVisible(visible) => {
            inner.selection_visible = visible;
            sync_selection(inner);
        }
        Command::StartDragSelect => {
            let previous_mode = inner.settings.mode;
            if inner.settings.mode != CaptureMode::Region {
                inner.settings.mode = CaptureMode::Region;
                inner.emit(FrameIntent::ModeChanged(CaptureMode::Region));
            }
            start_overlay(inner, OverlayPurpose::DragSelect, previous_mode);
        }
    }
}

fn drain_commands(inner: &mut Inner) {
    // Check before applying, not just after: the shell may
    // already be destroyed when the drain starts (a queued
    // Close applied by an earlier drain, Esc, WM_CLOSE), and
    // no further command may touch the destroyed windows.
    while !inner.destroyed {
        let command = inner
            .queue
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front());
        match command {
            Some(command) => apply_command(inner, command),
            None => break,
        }
    }
}

/// Shared keyboard handling for selection/toolbar/overlay.
/// Returns true when handled. Transport keys ignore repeats.
fn handle_key(inner: &mut Inner, vk: u16, repeat: bool) -> bool {
    const VK_R: u16 = 0x52;
    const VK_P: u16 = 0x50;
    const VK_S: u16 = 0x53;
    const VK_M: u16 = 0x4D;
    if vk == VK_ESCAPE.0 {
        // Ignore auto-repeat: holding Esc must perform at most
        // one step (e.g. cancel the overlay), not cascade into
        // the next Esc action (closing the shell) once the
        // first step settles. WM_CLOSE passes repeat=false, so
        // system close keeps its single-step Esc semantics.
        if repeat {
            return true;
        }
        if inner.custom_entry {
            inner.custom_entry = false;
            sync_toolbar(inner);
        } else if inner.overlay.is_some() {
            cancel_overlay(inner);
        } else if inner.state == FrameState::Countdown {
            cancel_countdown(inner);
        } else if inner.state == FrameState::Idle {
            inner.intent(FrameIntent::Close);
            destroy_shell(inner);
        }
        // Recording/paused: Esc deliberately does nothing, so a
        // take cannot be discarded by a stray keypress.
        return true;
    }
    if vk == VK_M {
        // Cycle Region → Window → Full screen, so the mode
        // stays reachable by keyboard even on a monitor too
        // narrow for a comfortable Mode control. This must
        // also work while a selection overlay is open:
        // cycling into Window (or Region) starts that mode's
        // picker overlay, and M has to advance past it to the
        // next mode instead of being swallowed by the overlay
        // guard below. apply_mode replaces/closes the overlay
        // (start_overlay keeps the original Esc-restore
        // snapshot, so Esc still restores the mode from before
        // the cycle sequence).
        if repeat || inner.custom_entry || inner.state != FrameState::Idle {
            return false;
        }
        let previous_mode = inner.settings.mode;
        apply_mode(inner, previous_mode.next(), previous_mode);
        return true;
    }
    if inner.custom_entry || inner.overlay.is_some() {
        return false;
    }
    match vk {
        VK_R if !repeat => {
            start_record(inner);
            true
        }
        VK_P if !repeat => {
            match inner.state {
                FrameState::Recording => inner.intent(FrameIntent::Pause),
                FrameState::Paused => inner.intent(FrameIntent::Resume),
                _ => return false,
            }
            sync_all(inner);
            true
        }
        VK_S if !repeat => {
            if matches!(inner.state, FrameState::Recording | FrameState::Paused) {
                inner.intent(FrameIntent::Stop);
                sync_all(inner);
                true
            } else {
                false
            }
        }
        _ if [VK_LEFT.0, VK_RIGHT.0, VK_UP.0, VK_DOWN.0].contains(&vk) => {
            if !inner.has_region || inner.state == FrameState::Encoding {
                return false;
            }
            let step = unsafe {
                if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                    10
                } else {
                    1
                }
            };
            let (dx, dy) = match vk {
                v if v == VK_LEFT.0 => (-step, 0),
                v if v == VK_RIGHT.0 => (step, 0),
                v if v == VK_UP.0 => (0, -step),
                _ => (0, step),
            };
            let monitor = region_monitor(inner);
            let nudged = nudge_region(inner.region, dx, dy, monitor);
            if nudged != inner.region {
                inner.region = nudged;
                sync_selection(inner);
                inner.emit(FrameIntent::RegionChanged);
            }
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

fn draw_selection(hdc: HDC, inner: &Inner) {
    {
        let m = inner.metrics;
        let window = window_rect(inner.region, m);
        // Paint-key background: converted to alpha 1, so the
        // ring is invisible but still grabs mouse clicks.
        fill_rect(
            hdc,
            RECT {
                left: 0,
                top: 0,
                right: window.width as i32,
                bottom: window.height as i32,
            },
            KEY_COLOUR,
        );
        let bounds = RECT {
            left: m.border,
            top: m.border,
            right: m.border + inner.region.width as i32,
            bottom: m.border + inner.region.height as i32,
        };
        let (colour_a, colour_b) = border_colours(inner);
        draw_dotted_border(hdc, bounds, m, colour_a, colour_b, inner.high_contrast);
        if !inner.state.resize_locked() {
            for (_, rect) in handle_rects(inner.region, m) {
                rounded_fill(
                    hdc,
                    region_rect(rect),
                    m.scaled(2.0),
                    rgb(255, 255, 255),
                    Some(rgb(0, 0, 0)),
                );
            }
        }
        match inner.state {
            FrameState::Idle => {
                draw_pill(
                    hdc,
                    size_readout_rect(inner.region, m),
                    rgb(32, 32, 32),
                    &format_size_readout(inner.region),
                    m,
                );
            }
            FrameState::Countdown => {
                let secs = inner.display.countdown_secs.unwrap_or(0);
                draw_pill(
                    hdc,
                    elapsed_tag_rect(inner.region, m),
                    RECORD_RED,
                    &format!("◷ {secs}"),
                    m,
                );
            }
            FrameState::Recording => {
                draw_pill(
                    hdc,
                    elapsed_tag_rect(inner.region, m),
                    RECORD_RED,
                    &format!("● {}", format_elapsed(inner.display.elapsed_secs)),
                    m,
                );
            }
            FrameState::Paused => {
                draw_pill(
                    hdc,
                    elapsed_tag_rect(inner.region, m),
                    PAUSED_AMBER,
                    &format!("❚❚ {}", format_elapsed(inner.display.elapsed_secs)),
                    m,
                );
            }
            FrameState::Encoding => {}
        }
    }
}

fn render_selection(inner: &mut Inner) {
    let window = window_rect(inner.region, inner.metrics);
    let mut surface = inner.selection_surface.take().unwrap_or_default();
    surface.present(
        inner.hwnd_selection,
        (window.x, window.y),
        (window.width as i32, window.height as i32),
        1,
        |hdc| draw_selection(hdc, inner),
    );
    inner.selection_surface = Some(surface);
}

fn draw_cursor_glyph(hdc: HDC, rect: RECT, colour: COLORREF, enabled: bool, m: FrameMetrics) {
    // Simple pointer arrow, with a slash when the cursor is off.
    let cx = (rect.left + rect.right) / 2;
    let cy = (rect.top + rect.bottom) / 2;
    let s = m.scaled(7.0);
    let points = [
        POINT {
            x: cx - s / 2,
            y: cy - s,
        },
        POINT {
            x: cx - s / 2,
            y: cy + s,
        },
        POINT {
            x: cx,
            y: cy + s / 3,
        },
        POINT {
            x: cx + s / 3,
            y: cy + s,
        },
        POINT {
            x: cx + s / 2 + 2,
            y: cy + s - 2,
        },
        POINT {
            x: cx + 1,
            y: cy + s / 3 - 1,
        },
        POINT {
            x: cx + s,
            y: cy + s / 3 - 1,
        },
    ];
    unsafe {
        let brush = CreateSolidBrush(colour);
        let pen = CreatePen(PS_SOLID, 1, colour);
        let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = Polygon(hdc, &points);
        if !enabled {
            let slash = CreatePen(PS_SOLID, 2, RECORD_RED);
            SelectObject(hdc, HGDIOBJ(slash.0));
            let _ = MoveToEx(hdc, cx - s, cy + s, None);
            let _ = LineTo(hdc, cx + s, cy - s);
            // Deselect before deleting, or DeleteObject fails
            // and the pen leaks on every paint.
            SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = DeleteObject(HGDIOBJ(slash.0));
        }
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn paint_toolbar(hwnd: HWND, inner: &Inner) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let m = inner.toolbar_metrics;
        let palette = palette(inner);
        let (width, height) = inner.toolbar_size();
        let radius = m.scaled(8.0);
        // Neutral edge only. Keyboard focus strengthens the
        // grey outline (`focus_outline`) instead of drawing an
        // accent-coloured ring: the toolbar holds focus after
        // every click, so an accent ring looked like a
        // permanent blue border around it.
        let focused = GetFocus() == hwnd;
        let outline = if focused {
            palette.focus_outline
        } else {
            palette.outline
        };
        rounded_fill(
            hdc,
            RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            radius,
            palette.surface,
            Some(outline),
        );
        if focused && inner.high_contrast {
            // High contrast: `focus_outline` and `outline`
            // are both the system window-text colour, so the
            // strengthened edge above is indistinguishable
            // from the unfocused one. Show focus by geometry
            // instead — a thicker ring inset from the edge,
            // in the same system colour, never the accent.
            let inset = m.scaled(3.0).max(2);
            rounded_outline(
                hdc,
                RECT {
                    left: inset,
                    top: inset,
                    right: width - inset,
                    bottom: height - inset,
                },
                (radius - inset).max(1),
                palette.focus_outline,
                m.scaled(2.0).max(2),
            );
        }

        let top = toolbar_top_strip_height(m, inner.toast.is_some(), inner.welcome);
        // Toast strip above the row.
        if let Some(toast) = &inner.toast {
            let strip = RECT {
                left: m.scaled(12.0),
                top: 0,
                right: width - m.scaled(12.0),
                bottom: m.scaled(38.0),
            };
            draw_text_in(hdc, strip, toast, palette.text, m.scaled(13.0), true, false);
        }
        // Welcome strip above the row.
        if inner.welcome {
            let toast_h = if inner.toast.is_some() {
                m.scaled(38.0)
            } else {
                0
            };
            draw_text_in(
                hdc,
                RECT {
                    left: m.scaled(12.0),
                    top: toast_h + m.scaled(4.0),
                    right: width - m.scaled(12.0),
                    bottom: toast_h + m.scaled(34.0),
                },
                "Drag to select an area, then press Record",
                palette.text,
                m.scaled(14.0),
                true,
                false,
            );
            let (checkbox, dismiss) = welcome_layout(inner);
            let box_size = m.scaled(16.0);
            let box_rect = RECT {
                left: checkbox.x,
                top: checkbox.y + (checkbox.height as i32 - box_size) / 2,
                right: checkbox.x + box_size,
                bottom: checkbox.y + (checkbox.height as i32 + box_size) / 2,
            };
            rounded_fill(
                hdc,
                box_rect,
                m.scaled(3.0),
                palette.surface,
                Some(palette.muted),
            );
            if inner.welcome_dont_show {
                draw_text_in(hdc, box_rect, "✓", inner.accent, m.scaled(13.0), true, true);
            }
            draw_text_in(
                hdc,
                RECT {
                    left: checkbox.x + box_size + m.scaled(6.0),
                    top: checkbox.y,
                    right: checkbox.x + checkbox.width as i32,
                    bottom: checkbox.y + checkbox.height as i32,
                },
                "Don't show again",
                palette.muted,
                m.scaled(13.0),
                false,
                false,
            );
            rounded_fill(hdc, region_rect(dismiss), m.scaled(6.0), inner.accent, None);
            draw_text_in(
                hdc,
                region_rect(dismiss),
                "Got it",
                rgb(255, 255, 255),
                m.scaled(13.0),
                true,
                true,
            );
        }

        // Main row.
        let layout = inner.layout();
        for separator_x in &layout.separators {
            fill_rect(
                hdc,
                RECT {
                    left: *separator_x,
                    top: top + m.scaled(10.0),
                    right: separator_x + 1,
                    bottom: top + m.toolbar - m.scaled(10.0),
                },
                palette.separator,
            );
        }
        for item in &layout.items {
            let rect = RECT {
                left: item.rect.x,
                top: item.rect.y + top,
                right: item.rect.x + item.rect.width as i32,
                bottom: item.rect.y + top + item.rect.height as i32,
            };
            let hovered = inner.hover == Some(item.control) && item.enabled;
            let pressed = inner.pressed == Some(item.control);
            match item.control {
                ToolbarControl::Drag => {
                    let cx = (rect.left + rect.right) / 2;
                    let cy = (rect.top + rect.bottom) / 2;
                    let dot = m.scaled(2.0).max(2);
                    for row in -1..=1 {
                        for col in -1..=0 {
                            fill_rect(
                                hdc,
                                RECT {
                                    left: cx + col * m.scaled(6.0) + m.scaled(2.0),
                                    top: cy + row * m.scaled(7.0),
                                    right: cx + col * m.scaled(6.0) + m.scaled(2.0) + dot,
                                    bottom: cy + row * m.scaled(7.0) + dot,
                                },
                                palette.muted,
                            );
                        }
                    }
                }
                ToolbarControl::Record => {
                    rounded_fill(hdc, rect, m.scaled(6.0), RECORD_RED, None);
                    draw_text_in(
                        hdc,
                        rect,
                        &item.label,
                        rgb(255, 255, 255),
                        m.scaled(14.0),
                        true,
                        true,
                    );
                }
                ToolbarControl::Progress => {
                    draw_text_in(
                        hdc,
                        RECT {
                            bottom: rect.top + (rect.bottom - rect.top) / 2 + m.scaled(2.0),
                            ..rect
                        },
                        &item.label,
                        palette.text,
                        m.scaled(13.0),
                        false,
                        false,
                    );
                    let track = RECT {
                        left: rect.left,
                        top: rect.bottom - m.scaled(8.0),
                        right: rect.right,
                        bottom: rect.bottom - m.scaled(4.0),
                    };
                    rounded_fill(hdc, track, m.scaled(2.0), palette.separator, None);
                    if let Some(progress) = inner.display.encoding_progress {
                        let filled =
                            ((track.right - track.left) as f32 * progress.clamp(0.0, 1.0)) as i32;
                        if filled > 0 {
                            rounded_fill(
                                hdc,
                                RECT {
                                    right: track.left + filled,
                                    ..track
                                },
                                m.scaled(2.0),
                                inner.accent,
                                None,
                            );
                        }
                    }
                }
                ToolbarControl::Cursor => {
                    if hovered || pressed {
                        rounded_fill(hdc, rect, m.scaled(6.0), palette.hover, None);
                    }
                    draw_cursor_glyph(
                        hdc,
                        rect,
                        if inner.settings.cursor {
                            palette.text
                        } else {
                            palette.muted
                        },
                        inner.settings.cursor,
                        m,
                    );
                    if inner.settings.cursor {
                        fill_rect(
                            hdc,
                            RECT {
                                left: rect.left + m.scaled(8.0),
                                top: rect.bottom - m.scaled(3.0),
                                right: rect.right - m.scaled(8.0),
                                bottom: rect.bottom - m.scaled(1.0),
                            },
                            inner.accent,
                        );
                    }
                }
                ToolbarControl::Elapsed => {
                    let colour = match inner.state {
                        FrameState::Paused => PAUSED_AMBER,
                        FrameState::Recording => palette.text,
                        _ => palette.muted,
                    };
                    let label = if inner.state == FrameState::Recording {
                        format!("● {}", item.label)
                    } else if inner.state == FrameState::Paused {
                        format!("❚❚ {}", item.label)
                    } else {
                        item.label.clone()
                    };
                    draw_text_in(hdc, rect, &label, colour, m.scaled(15.0), true, true);
                }
                _ => {
                    if hovered || pressed {
                        rounded_fill(hdc, rect, m.scaled(6.0), palette.hover, None);
                    }
                    let bold = matches!(
                        item.control,
                        ToolbarControl::Stop
                            | ToolbarControl::Pause
                            | ToolbarControl::Resume
                            | ToolbarControl::Cancel
                            | ToolbarControl::Countdown
                    );
                    let colour = if item.control == ToolbarControl::Countdown {
                        RECORD_RED
                    } else if item.enabled || item.control == ToolbarControl::SizeEstimate {
                        palette.text
                    } else {
                        palette.muted
                    };
                    if !item.label.is_empty() {
                        draw_text_in(hdc, rect, &item.label, colour, m.scaled(14.0), bold, true);
                    }
                }
            }
        }

        // Custom size entry strip below the row.
        if inner.custom_entry {
            let (width_edit, height_edit, apply, cancel) = custom_entry_layout(inner);
            draw_text_in(
                hdc,
                RECT {
                    left: width_edit.x + width_edit.width as i32,
                    top: width_edit.y,
                    right: height_edit.x,
                    bottom: width_edit.y + width_edit.height as i32,
                },
                "×",
                palette.muted,
                m.scaled(14.0),
                false,
                true,
            );
            for (rect, label) in [(apply, "Apply"), (cancel, "Cancel")] {
                rounded_fill(hdc, region_rect(rect), m.scaled(6.0), palette.hover, None);
                draw_text_in(
                    hdc,
                    region_rect(rect),
                    label,
                    palette.text,
                    m.scaled(13.0),
                    true,
                    true,
                );
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn draw_overlay(hdc: HDC, inner: &Inner) {
    {
        let Some(overlay) = &inner.overlay else {
            return;
        };
        let monitor = overlay.monitor;
        // Dim fill (paint key, converted to translucent black);
        // the cut-out rectangle is painted with the clear key.
        fill_rect(
            hdc,
            RECT {
                left: 0,
                top: 0,
                right: monitor.width as i32,
                bottom: monitor.height as i32,
            },
            KEY_COLOUR,
        );
        let cutout = match overlay.purpose {
            OverlayPurpose::DragSelect => overlay
                .start
                .map(|start| drag_region(start, overlay.current, monitor)),
            OverlayPurpose::WindowPick => overlay.hover,
        };
        if let Some(cutout) = cutout {
            let local = RECT {
                left: cutout.x - monitor.x,
                top: cutout.y - monitor.y,
                right: cutout.x - monitor.x + cutout.width as i32,
                bottom: cutout.y - monitor.y + cutout.height as i32,
            };
            fill_rect(hdc, local, CLEAR_KEY);
            draw_dotted_border(
                hdc,
                local,
                inner.metrics,
                rgb(0, 0, 0),
                rgb(255, 255, 255),
                inner.high_contrast,
            );
            // Size readout pill on the bottom edge (local coords).
            let pill = size_readout_rect(cutout, inner.metrics);
            let pill_local = Region::new(
                local.left + (pill.x - inner.metrics.border),
                local.top + (pill.y - inner.metrics.border),
                pill.width,
                pill.height,
            );
            draw_pill(
                hdc,
                pill_local,
                rgb(32, 32, 32),
                &format_size_readout(cutout),
                inner.metrics,
            );
        } else if overlay.purpose == OverlayPurpose::DragSelect {
            // Hint before the drag starts.
            let hint = RECT {
                left: 0,
                top: monitor.height as i32 / 2 - inner.metrics.scaled(20.0),
                right: monitor.width as i32,
                bottom: monitor.height as i32 / 2 + inner.metrics.scaled(20.0),
            };
            let pill = RECT {
                left: monitor.width as i32 / 2 - inner.metrics.scaled(260.0),
                right: monitor.width as i32 / 2 + inner.metrics.scaled(260.0),
                ..hint
            };
            rounded_fill(hdc, pill, inner.metrics.scaled(10.0), rgb(32, 32, 32), None);
            draw_text_in(
                hdc,
                hint,
                "Drag to select an area — Esc to cancel",
                rgb(255, 255, 255),
                inner.metrics.scaled(20.0),
                true,
                true,
            );
        }
    }
}

fn render_overlay(inner: &mut Inner) {
    let Some(overlay) = &inner.overlay else {
        return;
    };
    let monitor = overlay.monitor;
    let background_alpha = match overlay.purpose {
        OverlayPurpose::WindowPick => 70,
        OverlayPurpose::DragSelect => 115,
    };
    let mut surface = inner.overlay_surface.take().unwrap_or_default();
    surface.present(
        inner.hwnd_overlay,
        (monitor.x, monitor.y),
        (monitor.width as i32, monitor.height as i32),
        background_alpha,
        |hdc| draw_overlay(hdc, inner),
    );
    inner.overlay_surface = Some(surface);
}

// ---------------------------------------------------------------------------
// Window procedures
// ---------------------------------------------------------------------------

fn point_from_lparam(l: LPARAM) -> (i32, i32) {
    (
        (l.0 & 0xFFFF) as i16 as i32,
        ((l.0 >> 16) & 0xFFFF) as i16 as i32,
    )
}

fn key_repeat(l: LPARAM) -> bool {
    l.0 & (1 << 30) != 0
}

extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_KEYDOWN && (w.0 as u16 == VK_RETURN.0 || w.0 as u16 == VK_ESCAPE.0) {
            let parent = GetParent(hwnd).unwrap_or_default();
            let cancel = usize::from(w.0 as u16 == VK_ESCAPE.0);
            let _ = PostMessageW(parent, WM_APP_APPLY_SIZE, WPARAM(cancel), LPARAM(0));
            return LRESULT(0);
        }
        let parent = GetParent(hwnd).unwrap_or_default();
        let ptr = inner_ptr(parent);
        if !ptr.is_null() {
            let orig = (*ptr).orig_edit_proc;
            if orig.is_some() {
                return CallWindowProcW(orig, hwnd, msg, w, l);
            }
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

extern "system" fn selection_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = inner_ptr(hwnd);
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let inner = &mut *ptr;
        match msg {
            // Alt+F4 / system close: route through the Esc path
            // instead of DefWindowProc destroying just this
            // window (which would leave the other shell windows
            // and the app state behind). Esc semantics apply:
            // idle closes, overlay/countdown cancel, recording
            // is deliberately not interrupted.
            WM_CLOSE => {
                handle_key(inner, VK_ESCAPE.0, false);
                LRESULT(0)
            }
            WM_PAINT => {
                render_selection(inner);
                let _ = ValidateRect(hwnd, None);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                let point = point_from_lparam(l);
                let window = window_rect(inner.region, inner.metrics);
                let zone = hit_zone(point, window, inner.metrics, inner.state);
                let mode = match zone {
                    Zone::Handle(edge) => Some(DragMode::Resize(edge)),
                    Zone::Border | Zone::Tag | Zone::SizeReadout => Some(DragMode::Move),
                    Zone::Interior => None,
                };
                if let Some(mode) = mode {
                    inner.emit(FrameIntent::FrameClicked);
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    inner.selection_drag = Some(Drag {
                        mode,
                        start_cursor: cursor,
                        start_region: inner.region,
                    });
                    SetCapture(hwnd);
                    let _ = SetFocus(hwnd);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some(drag) = inner.selection_drag {
                    // A take may have started mid-gesture (e.g. R
                    // while holding a handle): never commit a
                    // resize while locked. Move drags continue.
                    if matches!(drag.mode, DragMode::Resize(_)) && inner.state.resize_locked() {
                        inner.selection_drag = None;
                        let _ = ReleaseCapture();
                        return LRESULT(0);
                    }
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    let dx = cursor.x - drag.start_cursor.x;
                    let dy = cursor.y - drag.start_cursor.y;
                    let monitor = region_monitor(inner);
                    let region = match drag.mode {
                        DragMode::Move => clamp_region(
                            Region::new(
                                drag.start_region.x + dx,
                                drag.start_region.y + dy,
                                drag.start_region.width,
                                drag.start_region.height,
                            ),
                            monitor,
                        ),
                        DragMode::Resize(edge) => {
                            resize_region_clamped(drag.start_region, edge, dx, dy, monitor)
                        }
                    };
                    if region != inner.region {
                        inner.region = region;
                        sync_selection(inner);
                        sync_toolbar(inner);
                        inner.emit(FrameIntent::RegionChanged);
                    }
                } else {
                    let point = point_from_lparam(l);
                    let window = window_rect(inner.region, inner.metrics);
                    let zone = hit_zone(point, window, inner.metrics, inner.state);
                    let text = match zone {
                        Zone::Handle(_) => "Drag to resize",
                        Zone::Border if inner.state == FrameState::Recording => {
                            "Resize is locked while recording — drag to move"
                        }
                        Zone::Border if inner.state == FrameState::Paused => {
                            "Resize is locked while paused — drag to move"
                        }
                        Zone::Border => "Drag to move",
                        Zone::Tag => "Elapsed recording time — drag to move",
                        Zone::SizeReadout => "Recording size — drag to move",
                        Zone::Interior => "Drag the border to move; drag a handle to resize",
                    };
                    update_selection_tooltip(inner, text);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if inner.selection_drag.take().is_some() {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                let mut client = cursor;
                let _ = ScreenToClient(hwnd, &mut client);
                let window = window_rect(inner.region, inner.metrics);
                let zone = hit_zone((client.x, client.y), window, inner.metrics, inner.state);
                let cursor_id = match zone {
                    Zone::Handle(Edge::Left | Edge::Right) => IDC_SIZEWE,
                    Zone::Handle(Edge::Top | Edge::Bottom) => IDC_SIZENS,
                    Zone::Handle(Edge::TopLeft | Edge::BottomRight) => IDC_SIZENWSE,
                    Zone::Handle(Edge::TopRight | Edge::BottomLeft) => IDC_SIZENESW,
                    Zone::Border | Zone::Tag | Zone::SizeReadout => IDC_SIZEALL,
                    Zone::Interior => IDC_ARROW,
                };
                if let Ok(hcursor) = LoadCursorW(None, cursor_id) {
                    SetCursor(hcursor);
                }
                LRESULT(1)
            }
            WM_KEYDOWN => {
                if handle_key(inner, w.0 as u16, key_repeat(l)) {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, w, l)
                }
            }
            WM_APP_SHOW => {
                // A relaunch post bypasses the command queue;
                // apply anything already queued first so it
                // cannot overtake an earlier setter.
                drain_commands(inner);
                show_shell(inner);
                if w.0 == 1 {
                    inner.emit(FrameIntent::OpenSettings);
                }
                LRESULT(0)
            }
            WM_APP_SET_STATE => {
                drain_commands(inner);
                if let Some(state) = state_from_code(w.0) {
                    apply_state(inner, state);
                }
                LRESULT(0)
            }
            WM_APP_SET_REGION_SIZE => {
                drain_commands(inner);
                if !inner.state.resize_locked() && w.0 > 0 && l.0 > 0 {
                    apply_preset_choice(inner, w.0 as u32, l.0 as u32);
                }
                LRESULT(0)
            }
            WM_APP_COMMAND => {
                drain_commands(inner);
                LRESULT(0)
            }
            WM_APP_CLOSE => {
                drain_commands(inner);
                destroy_shell(inner);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                inner.metrics = FrameMetrics::for_dpi((w.0 & 0xFFFF) as u32);
                inner.region = clamp_region(inner.region, region_monitor(inner));
                sync_all(inner);
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                refresh_theme(inner);
                repaint(inner);
                LRESULT(0)
            }
            WM_DESTROY => {
                inner.destroyed = true;
                inner.countdown.cancel();
                inner.display.countdown_secs = None;
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

fn toolbar_control_at(inner: &Inner, point: (i32, i32)) -> Option<ToolbarControl> {
    let top = toolbar_top_strip_height(inner.toolbar_metrics, inner.toast.is_some(), inner.welcome);
    inner.layout().control_at((point.0, point.1 - top))
}

fn contains_region(region: Region, point: (i32, i32)) -> bool {
    point.0 >= region.x
        && point.0 < region.x + region.width as i32
        && point.1 >= region.y
        && point.1 < region.y + region.height as i32
}

extern "system" fn toolbar_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = inner_ptr(hwnd);
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let inner = &mut *ptr;
        match msg {
            // Alt+F4 / system close: route through the Esc path
            // instead of DefWindowProc destroying just this
            // window (which would leave the other shell windows
            // and the app state behind). Esc semantics apply:
            // idle closes, overlay/countdown cancel, recording
            // is deliberately not interrupted.
            WM_CLOSE => {
                handle_key(inner, VK_ESCAPE.0, false);
                LRESULT(0)
            }
            WM_PAINT => {
                paint_toolbar(hwnd, inner);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            // Focus strengthens the neutral edge (see
            // paint_toolbar); repaint so it tracks focus
            // moving between the shell windows and the app.
            WM_SETFOCUS | WM_KILLFOCUS => {
                repaint(inner);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let point = point_from_lparam(l);
                let _ = SetFocus(hwnd);
                // Welcome strip.
                if inner.welcome {
                    let (checkbox, dismiss) = welcome_layout(inner);
                    if contains_region(checkbox, point) {
                        inner.welcome_dont_show = !inner.welcome_dont_show;
                        repaint(inner);
                        return LRESULT(0);
                    }
                    if contains_region(dismiss, point) {
                        inner.welcome = false;
                        let dont_show_again = inner.welcome_dont_show;
                        sync_toolbar(inner);
                        inner.emit(FrameIntent::WelcomeDismissed { dont_show_again });
                        return LRESULT(0);
                    }
                }
                // Custom entry strip.
                if inner.custom_entry {
                    let (_, _, apply, cancel) = custom_entry_layout(inner);
                    if contains_region(apply, point) {
                        apply_custom_entry(inner);
                        return LRESULT(0);
                    }
                    if contains_region(cancel, point) {
                        inner.custom_entry = false;
                        sync_toolbar(inner);
                        return LRESULT(0);
                    }
                }
                match toolbar_control_at(inner, point) {
                    Some(ToolbarControl::Drag) | None => {
                        inner.emit(FrameIntent::FrameClicked);
                        let mut cursor = POINT::default();
                        let _ = GetCursorPos(&mut cursor);
                        // Drag from the row as displayed, which
                        // clamping may have displaced from the
                        // intended row; the intended row itself
                        // only moves if the drag actually moves.
                        inner.toolbar_drag = Some((cursor, inner.displayed_row_position(), false));
                        SetCapture(hwnd);
                    }
                    Some(control) if control.is_clickable() => {
                        inner.pressed = Some(control);
                        repaint(inner);
                        toolbar_control_clicked(inner, control);
                        inner.pressed = None;
                        repaint(inner);
                    }
                    Some(_) => {
                        // Display-only area: drag the toolbar.
                        let mut cursor = POINT::default();
                        let _ = GetCursorPos(&mut cursor);
                        inner.toolbar_drag = Some((cursor, inner.displayed_row_position(), false));
                        SetCapture(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some((start_cursor, start_row, _)) = inner.toolbar_drag {
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    if cursor.x != start_cursor.x || cursor.y != start_cursor.y {
                        if let Some(drag) = &mut inner.toolbar_drag {
                            drag.2 = true;
                        }
                    }
                    // Drag in row coordinates, converting to the
                    // window top for the strip currently showing,
                    // so a strip appearing/expiring mid-drag does
                    // not make the row jump.
                    let row = (
                        start_row.0 + cursor.x - start_cursor.x,
                        start_row.1 + cursor.y - start_cursor.y,
                    );
                    let window = toolbar_window_position(
                        row,
                        inner.toolbar_metrics,
                        inner.toast.is_some(),
                        inner.welcome,
                    );
                    let size = inner.toolbar_size();
                    let centre = POINT {
                        x: window.0 + size.0 / 2,
                        y: window.1 + size.1 / 2,
                    };
                    let work = monitor_areas_at(centre).1;
                    inner.toolbar_pos = clamp_toolbar_position(window, size, work);
                    // Dragging is explicit placement: adopt the
                    // clamped row as the intended row, so a
                    // strip expiring afterwards keeps the row
                    // where it was dragged to, and move the
                    // anchor to the monitor under the centre.
                    // The adopted point is clamped inside that
                    // work area: an oversized toolbar centred
                    // on it displays with its top-left on a
                    // neighbour, and adopting that point would
                    // re-anchor placement there. A move message
                    // with no cursor movement yet (a click) does
                    // not adopt a clamp-displaced row.
                    if inner.toolbar_drag.is_some_and(|drag| drag.2) {
                        inner.toolbar_anchor_work = Some(work);
                        inner.toolbar_row =
                            toolbar_anchor_point(inner.displayed_row_position(), work);
                    }
                    sync_toolbar(inner);
                } else {
                    let point = point_from_lparam(l);
                    let hover = toolbar_control_at(inner, point);
                    if hover != inner.hover {
                        inner.hover = hover;
                        repaint(inner);
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut track);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                inner.hover = None;
                repaint(inner);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if let Some((_, start_row, moved)) = inner.toolbar_drag.take() {
                    let _ = ReleaseCapture();
                    // Report the intended row position,
                    // excluding any strip above it, for
                    // persistence. A click without movement
                    // while clamping displaces the window does
                    // not report a move (or adopt the displaced
                    // row as intended); a drag that ends back
                    // at the grab row still adopts that row.
                    if moved {
                        let intended_before = inner.row_position();
                        // Clamp the adopted point inside the
                        // anchor work area (see the drag-move
                        // adoption): the persisted position must
                        // re-select the same anchor next launch
                        // even when an oversized toolbar displays
                        // centred with its top-left on a neighbour.
                        inner.toolbar_row = match inner.toolbar_anchor_work {
                            Some(work) => {
                                toolbar_anchor_point(inner.displayed_row_position(), work)
                            }
                            None => inner.displayed_row_position(),
                        };
                        if inner.row_position() != start_row
                            || inner.row_position() != intended_before
                        {
                            let (x, y) = inner.row_position();
                            inner.emit(FrameIntent::ToolbarMoved { x, y });
                        }
                    }
                }
                inner.pressed = None;
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                let mut client = cursor;
                let _ = ScreenToClient(hwnd, &mut client);
                let cursor_id = match toolbar_control_at(inner, (client.x, client.y)) {
                    Some(ToolbarControl::Drag) => IDC_SIZEALL,
                    Some(control) if control.is_clickable() => IDC_HAND,
                    _ => IDC_ARROW,
                };
                if let Ok(hcursor) = LoadCursorW(None, cursor_id) {
                    SetCursor(hcursor);
                }
                LRESULT(1)
            }
            WM_KEYDOWN => {
                if handle_key(inner, w.0 as u16, key_repeat(l)) {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, w, l)
                }
            }
            WM_TIMER => {
                match w.0 {
                    TIMER_COUNTDOWN => countdown_poll(inner),
                    TIMER_TOAST => {
                        let _ = KillTimer(hwnd, TIMER_TOAST);
                        inner.toast = None;
                        sync_toolbar(inner);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_APP_APPLY_SIZE => {
                if w.0 == 1 {
                    inner.custom_entry = false;
                    sync_toolbar(inner);
                    let _ = SetFocus(hwnd);
                } else {
                    apply_custom_entry(inner);
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                inner.toolbar_metrics = FrameMetrics::for_dpi((w.0 & 0xFFFF) as u32);
                sync_toolbar(inner);
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                refresh_theme(inner);
                repaint(inner);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

extern "system" fn overlay_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = inner_ptr(hwnd);
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let inner = &mut *ptr;
        match msg {
            // Alt+F4 / system close: route through the Esc path
            // instead of DefWindowProc destroying just this
            // window (which would leave the other shell windows
            // and the app state behind). Esc semantics apply:
            // idle closes, overlay/countdown cancel, recording
            // is deliberately not interrupted.
            WM_CLOSE => {
                handle_key(inner, VK_ESCAPE.0, false);
                LRESULT(0)
            }
            WM_PAINT => {
                render_overlay(inner);
                let _ = ValidateRect(hwnd, None);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                let point = point_from_lparam(l);
                let Some(overlay) = &inner.overlay else {
                    return LRESULT(0);
                };
                let screen = (point.0 + overlay.monitor.x, point.1 + overlay.monitor.y);
                match overlay.purpose {
                    OverlayPurpose::DragSelect => {
                        if let Some(overlay) = &mut inner.overlay {
                            overlay.start = Some(screen);
                            overlay.current = screen;
                        }
                        SetCapture(hwnd);
                        sync_overlay(inner);
                    }
                    OverlayPurpose::WindowPick => {
                        update_window_hover(inner, screen);
                        if let Some(hover) = inner.overlay.as_ref().and_then(|o| o.hover) {
                            // Intersect with the overlay monitor
                            // before the minimum-size policy, so a
                            // partially off-screen window records
                            // its visible part only.
                            let monitor = inner
                                .overlay
                                .as_ref()
                                .map(|overlay| overlay.monitor)
                                .unwrap_or_else(|| region_monitor(inner));
                            if let Some(region) = window_pick_region(hover, monitor) {
                                finish_selection(inner, region);
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let point = point_from_lparam(l);
                let Some(overlay) = &inner.overlay else {
                    return LRESULT(0);
                };
                let screen = (point.0 + overlay.monitor.x, point.1 + overlay.monitor.y);
                match overlay.purpose {
                    OverlayPurpose::DragSelect => {
                        if overlay.start.is_some() {
                            if let Some(overlay) = &mut inner.overlay {
                                overlay.current = screen;
                            }
                            sync_overlay(inner);
                        }
                    }
                    OverlayPurpose::WindowPick => update_window_hover(inner, screen),
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let point = point_from_lparam(l);
                let Some(overlay) = &inner.overlay else {
                    return LRESULT(0);
                };
                if overlay.purpose == OverlayPurpose::DragSelect {
                    let _ = ReleaseCapture();
                    let screen = (point.0 + overlay.monitor.x, point.1 + overlay.monitor.y);
                    let monitor = overlay.monitor;
                    let start = overlay.start;
                    if let Some(overlay) = &mut inner.overlay {
                        overlay.current = screen;
                    }
                    match start.and_then(|start| finalise_drag_region(start, screen, monitor)) {
                        Some(region) => finish_selection(inner, region),
                        None => {
                            if let Some(overlay) = &mut inner.overlay {
                                overlay.start = None;
                            }
                            sync_overlay(inner);
                            show_toast_inner(
                                inner,
                                format!(
                                    "Drag a larger area (minimum {} × {})",
                                    MIN_REGION.0, MIN_REGION.1
                                ),
                            );
                        }
                    }
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let cursor_id = match inner.overlay.as_ref().map(|o| o.purpose) {
                    Some(OverlayPurpose::WindowPick) => IDC_HAND,
                    _ => IDC_CROSS,
                };
                if let Ok(hcursor) = LoadCursorW(None, cursor_id) {
                    SetCursor(hcursor);
                }
                LRESULT(1)
            }
            WM_KEYDOWN => {
                if handle_key(inner, w.0 as u16, key_repeat(l)) {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, w, l)
                }
            }
            WM_TIMER if w.0 == TIMER_WINDOW_PICK => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                update_window_hover(inner, (cursor.x, cursor.y));
                LRESULT(0)
            }
            WM_DPICHANGED => {
                inner.metrics = FrameMetrics::for_dpi((w.0 & 0xFFFF) as u32);
                sync_overlay(inner);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

// ---------------------------------------------------------------------------
// FrameWindow / FrameHandle
// ---------------------------------------------------------------------------

fn register_class(hinstance: HINSTANCE, name: &str, proc: WNDPROC, dropshadow: bool) -> Vec<u16> {
    let class_name = wide(name);
    let class = WNDCLASSW {
        style: if dropshadow {
            CS_DROPSHADOW
        } else {
            WNDCLASS_STYLES(0)
        },
        lpfnWndProc: proc,
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // Ignore "class already exists" on re-creation.
    unsafe {
        let _ = RegisterClassW(&class);
    }
    class_name
}

fn create_window(
    hinstance: HINSTANCE,
    class_name: &[u16],
    title: &str,
    ex_style: WINDOW_EX_STYLE,
    style: WINDOW_STYLE,
    rect: Region,
    parent: HWND,
) -> Result<HWND, FrameError> {
    let title = wide(title);
    unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
            rect.x,
            rect.y,
            rect.width as i32,
            rect.height as i32,
            parent,
            None,
            hinstance,
            None,
        )
        .map_err(|e| FrameError::Os(e.to_string()))
    }
}

fn exclude_from_capture(hwnd: HWND) {
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
}

fn create_tooltip(hinstance: HINSTANCE, parent: HWND) -> HWND {
    unsafe {
        let tooltip = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASS,
            PCWSTR::null(),
            WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX),
            0,
            0,
            0,
            0,
            parent,
            None,
            hinstance,
            None,
        )
        .unwrap_or_default();
        if !tooltip.0.is_null() {
            // Tooltips are topmost popups of their own: without
            // this they would be captured wherever they overlap
            // the region, unlike the shell windows they belong
            // to. Best effort, like the other shell windows.
            exclude_from_capture(tooltip);
            SendMessageW(tooltip, TTM_SETMAXTIPWIDTH, WPARAM(0), LPARAM(340));
        }
        tooltip
    }
}

/// Native Windows shell windows. Single-threaded: create, show
/// and run the message loop on the same thread. Windows stay
/// hidden until [`FrameWindow::show`] (or a relaunch show
/// message); with `restored_region: false`, showing starts the
/// dimmed drag-select overlay.
pub struct FrameWindow {
    inner: *mut Inner,
    // Tied to the creating thread's message queue: !Send + !Sync.
    _thread: std::marker::PhantomData<*mut ()>,
}

impl FrameWindow {
    pub fn new(config: FrameConfig, callback: FrameCallback) -> Result<Self, FrameError> {
        unsafe {
            // Per-monitor DPI awareness V2. Best effort: fails
            // harmlessly if the manifest already set it.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            let hinstance = HINSTANCE(
                GetModuleHandleW(PCWSTR::null())
                    .map_err(|e| FrameError::Os(e.to_string()))?
                    .0,
            );
            let selection_class =
                register_class(hinstance, "CropLoopFrame", Some(selection_proc), false);
            let toolbar_class =
                register_class(hinstance, "CropLoopToolbar", Some(toolbar_proc), true);
            let overlay_class =
                register_class(hinstance, "CropLoopOverlay", Some(overlay_proc), false);

            let queue: CommandQueue = Arc::new(Mutex::new(VecDeque::new()));
            let inner = Box::into_raw(Box::new(Inner {
                region: config.region,
                state: config.state,
                settings: config.settings.normalised(),
                display: ToolbarDisplay::default(),
                countdown: CountdownTimer::new(),
                epoch: Instant::now(),
                metrics: FrameMetrics::default(),
                toolbar_metrics: FrameMetrics::default(),
                callback,
                queue,
                hwnd_selection: HWND::default(),
                hwnd_toolbar: HWND::default(),
                hwnd_overlay: HWND::default(),
                edit_width: HWND::default(),
                edit_height: HWND::default(),
                orig_edit_proc: None,
                custom_entry: false,
                welcome: config.show_welcome,
                welcome_dont_show: false,
                toast: None,
                hover: None,
                pressed: None,
                selection_drag: None,
                toolbar_drag: None,
                overlay: None,
                // Remembered row position for now; converted to
                // the window top below once toolbar metrics (and
                // thus the current strip height) are known. The
                // intended row is settled from the placed window
                // position before the first sync.
                toolbar_pos: config.toolbar_position.unwrap_or((0, 0)),
                toolbar_row: config.toolbar_position.unwrap_or((0, 0)),
                toolbar_anchor_work: None,
                toolbar_fit_width: None,
                has_region: config.restored_region,
                selection_visible: true,
                dark: false,
                high_contrast: false,
                accent: rgb(0, 120, 212),
                tooltip_toolbar: HWND::default(),
                tooltip_selection: HWND::default(),
                tooltip_texts: Vec::new(),
                tooltip_tool_ids: Vec::new(),
                tooltip_signature: Vec::new(),
                selection_tooltip_text: Vec::new(),
                selection_surface: None,
                overlay_surface: None,
                shown: false,
                destroyed: false,
            }));
            let inner_ref = &mut *inner;

            let create = |inner_ref: &mut Inner| -> Result<(), FrameError> {
                let window = window_rect(config.region, FrameMetrics::default());
                inner_ref.hwnd_selection = create_window(
                    hinstance,
                    &selection_class,
                    "CropLoop",
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                    WS_POPUP,
                    window,
                    HWND::default(),
                )?;
                SetWindowLongPtrW(
                    inner_ref.hwnd_selection,
                    GWLP_USERDATA,
                    inner_ref as *mut Inner as isize,
                );
                exclude_from_capture(inner_ref.hwnd_selection);
                inner_ref.metrics =
                    FrameMetrics::for_dpi(GetDpiForWindow(inner_ref.hwnd_selection));
                inner_ref.region = clamp_region(inner_ref.region, region_monitor(inner_ref));

                inner_ref.hwnd_toolbar = create_window(
                    hinstance,
                    &toolbar_class,
                    "CropLoop toolbar",
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                    WS_POPUP,
                    Region::new(inner_ref.toolbar_pos.0, inner_ref.toolbar_pos.1, 720, 44),
                    HWND::default(),
                )?;
                SetWindowLongPtrW(
                    inner_ref.hwnd_toolbar,
                    GWLP_USERDATA,
                    inner_ref as *mut Inner as isize,
                );
                exclude_from_capture(inner_ref.hwnd_toolbar);
                inner_ref.toolbar_metrics =
                    FrameMetrics::for_dpi(GetDpiForWindow(inner_ref.hwnd_toolbar));
                // Rounded corners + acrylic backdrop where the OS
                // supports them; layered alpha/region approximate
                // them elsewhere. Best effort.
                let corner_preference: u32 = 2; // DWMWCP_ROUND
                let _ = DwmSetWindowAttribute(
                    inner_ref.hwnd_toolbar,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &corner_preference as *const u32 as *const c_void,
                    std::mem::size_of::<u32>() as u32,
                );
                let backdrop: u32 = 3; // DWMSBT_TRANSIENTWINDOW (acrylic)
                let _ = DwmSetWindowAttribute(
                    inner_ref.hwnd_toolbar,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    &backdrop as *const u32 as *const c_void,
                    std::mem::size_of::<u32>() as u32,
                );

                inner_ref.hwnd_overlay = create_window(
                    hinstance,
                    &overlay_class,
                    "CropLoop selection",
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                    WS_POPUP,
                    region_monitor(inner_ref),
                    HWND::default(),
                )?;
                SetWindowLongPtrW(
                    inner_ref.hwnd_overlay,
                    GWLP_USERDATA,
                    inner_ref as *mut Inner as isize,
                );
                exclude_from_capture(inner_ref.hwnd_overlay);

                // Custom size entry edits (children of the toolbar,
                // shown only in the custom strip).
                let edit_class = wide("EDIT");
                for (id, slot) in [
                    (EDIT_WIDTH_ID, &mut inner_ref.edit_width),
                    (EDIT_HEIGHT_ID, &mut inner_ref.edit_height),
                ] {
                    let edit = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(edit_class.as_ptr()),
                        PCWSTR::null(),
                        WS_CHILD
                            | WS_BORDER
                            | WINDOW_STYLE(ES_NUMBER as u32)
                            | WINDOW_STYLE(ES_CENTER as u32),
                        0,
                        0,
                        10,
                        10,
                        inner_ref.hwnd_toolbar,
                        HMENU(id as *mut c_void),
                        hinstance,
                        None,
                    )
                    .map_err(|e| FrameError::Os(e.to_string()))?;
                    *slot = edit;
                    let orig =
                        SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
                    if inner_ref.orig_edit_proc.is_none() && orig != 0 {
                        inner_ref.orig_edit_proc = std::mem::transmute::<isize, WNDPROC>(orig);
                    }
                }

                inner_ref.tooltip_toolbar = create_tooltip(hinstance, inner_ref.hwnd_toolbar);
                inner_ref.tooltip_selection = create_tooltip(hinstance, inner_ref.hwnd_selection);
                Ok(())
            };
            if let Err(error) = create(inner_ref) {
                for hwnd in [
                    inner_ref.hwnd_overlay,
                    inner_ref.hwnd_toolbar,
                    inner_ref.hwnd_selection,
                ] {
                    if !hwnd.0.is_null() {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(hwnd);
                    }
                }
                drop(Box::from_raw(inner));
                return Err(error);
            }

            refresh_theme(inner_ref);
            if config.toolbar_position.is_none() {
                let work = monitor_areas(inner_ref.hwnd_selection).1;
                // First placement anchors to the selection
                // monitor's work area, even if an oversized
                // toolbar centred on it displays with its
                // top-left on a neighbour.
                inner_ref.toolbar_anchor_work = Some(work);
                let size = inner_ref.toolbar_size();
                inner_ref.toolbar_pos =
                    default_toolbar_position(work, size, inner_ref.toolbar_metrics);
                // Avoid covering the rectangle (and its handles)
                // at first placement where there is room above or
                // below it; a remembered/dragged position wins.
                let frame = window_rect(inner_ref.region, inner_ref.metrics);
                let overlaps = inner_ref.toolbar_pos.0 < frame.x + frame.width as i32
                    && inner_ref.toolbar_pos.0 + size.0 > frame.x
                    && inner_ref.toolbar_pos.1 < frame.y + frame.height as i32
                    && inner_ref.toolbar_pos.1 + size.1 > frame.y;
                if overlaps {
                    let margin = inner_ref.toolbar_metrics.scaled(16.0);
                    let centred_x = frame.x + (frame.width as i32 - size.0) / 2;
                    let above = frame.y - size.1 - margin;
                    let below = frame.y + frame.height as i32 + margin;
                    if above >= work.y {
                        inner_ref.toolbar_pos =
                            clamp_toolbar_position((centred_x, above), size, work);
                    } else if below + size.1 <= work.y + work.height as i32 {
                        inner_ref.toolbar_pos =
                            clamp_toolbar_position((centred_x, below), size, work);
                    }
                }
            } else if let Some(row) = config.toolbar_position {
                // Persisted position is the main row, excluding
                // strips: compensate for the strip showing now
                // (welcome at launch; no toast yet) so the row
                // lands where it was left.
                inner_ref.toolbar_pos = toolbar_window_position(
                    row,
                    inner_ref.toolbar_metrics,
                    inner_ref.toast.is_some(),
                    inner_ref.welcome,
                );
            }
            // Settle the intended row from the launch placement
            // above; from here syncs clamp only the placed
            // window position, never this row. With a launch
            // anchor set, clamp the settled point inside it so
            // an oversized toolbar centred on the anchor does
            // not settle (or later persist) a row point on a
            // neighbour.
            inner_ref.toolbar_row = match inner_ref.toolbar_anchor_work {
                Some(work) => toolbar_anchor_point(inner_ref.displayed_row_position(), work),
                None => inner_ref.displayed_row_position(),
            };
            sync_all(inner_ref);
            Ok(Self {
                inner,
                _thread: std::marker::PhantomData,
            })
        }
    }

    /// Show the toolbar and rectangle without stealing focus
    /// (the drag-select overlay, when it starts, does take focus
    /// so Esc works).
    pub fn show(&self) {
        let inner = unsafe { &mut *self.inner };
        show_shell(inner);
    }

    /// Cross-thread handle. The windows stay owned by the thread
    /// running the message loop; the handle only posts to them.
    pub fn handle(&self) -> FrameHandle {
        let inner = self.inner_ref();
        FrameHandle {
            hwnd: inner.hwnd_selection.0 as isize,
            queue: Arc::clone(&inner.queue),
        }
    }

    fn inner_ref(&self) -> &Inner {
        unsafe { &*self.inner }
    }

    fn inner_mut(&mut self) -> &mut Inner {
        unsafe { &mut *self.inner }
    }

    pub fn region(&self) -> Region {
        self.inner_ref().region
    }

    pub fn state(&self) -> FrameState {
        self.inner_ref().state
    }

    pub fn toolbar_state(&self) -> ToolbarState {
        self.inner_ref().state.into()
    }

    pub fn settings(&self) -> ToolbarSettings {
        self.inner_ref().settings
    }

    /// Set the region (clamped to its monitor) and report the
    /// applied region as `RegionChanged`.
    pub fn set_region(&mut self, region: Region) {
        drain_commands(self.inner_mut());
        apply_command(self.inner_mut(), Command::SetRegion(region));
    }

    pub fn set_state(&mut self, state: FrameState) {
        drain_commands(self.inner_mut());
        apply_state(self.inner_mut(), state);
    }

    pub fn set_toolbar_state(&mut self, state: ToolbarState) {
        // Queued handle commands were issued first; applying
        // this directly would let it overtake them.
        drain_commands(self.inner_mut());
        apply_state(self.inner_mut(), state.into());
    }

    pub fn set_toolbar_settings(&mut self, settings: ToolbarSettings) {
        drain_commands(self.inner_mut());
        apply_command(self.inner_mut(), Command::SetSettings(settings));
    }

    pub fn show_toast(&mut self, message: &str) {
        drain_commands(self.inner_mut());
        show_toast_inner(self.inner_mut(), message.to_string());
    }

    pub fn set_welcome_prompt(&mut self, show: bool) {
        drain_commands(self.inner_mut());
        apply_command(self.inner_mut(), Command::Welcome(show));
    }

    pub fn start_drag_select(&mut self) {
        drain_commands(self.inner_mut());
        apply_command(self.inner_mut(), Command::StartDragSelect);
    }

    pub fn close(&mut self) {
        drain_commands(self.inner_mut());
        destroy_shell(self.inner_mut());
    }

    /// Raw HWND of the selection window as isize. The toolbar
    /// and overlay have their own handles below; all three ask
    /// for capture exclusion themselves, but the app should still
    /// exclude all three where it manages exclusion explicitly.
    pub fn raw_handle(&self) -> isize {
        self.inner_ref().hwnd_selection.0 as isize
    }

    pub fn toolbar_raw_handle(&self) -> isize {
        self.inner_ref().hwnd_toolbar.0 as isize
    }

    pub fn overlay_raw_handle(&self) -> isize {
        self.inner_ref().hwnd_overlay.0 as isize
    }

    /// Poll the delayed-start countdown deadline now, emitting
    /// `Record` if it has elapsed. [`FrameWindow::run_message_loop`]
    /// calls this internally on its wait timeouts; a host that
    /// pumps messages itself (the frame self-test) must call it
    /// periodically instead — `WM_TIMER` is low-priority and
    /// can be starved indefinitely by a busy queue, so a pump
    /// that only dispatches messages can leave the countdown
    /// stuck on its first second forever (reproduced in CI).
    /// A no-op when no countdown is live, and after the shell
    /// has closed it emits nothing even past the deadline.
    pub fn poll_countdown(&mut self) {
        if self.inner_ref().countdown.is_active() || self.inner_ref().state == FrameState::Countdown
        {
            countdown_poll(self.inner_mut());
        }
    }

    /// Blocking message loop; returns when the shell is closed.
    ///
    /// While a delayed-start countdown is live the wait is
    /// bounded by its next deadline boundary and the deadline
    /// is polled on timeout and after every dispatched batch.
    /// `WM_TIMER` alone cannot be trusted for this: it is
    /// low-priority (delivered only when the queue is otherwise
    /// empty), so under a busy queue — or if the timer was
    /// replaced/killed — a tick-counted countdown stalls on
    /// its first second (beta.3 hardware report). With no
    /// countdown running this is the plain blocking
    /// `GetMessageW` loop, at no idle cost.
    pub fn run_message_loop(&mut self) {
        unsafe {
            'outer: loop {
                if self.inner_ref().destroyed {
                    break;
                }
                let Some(wait_ms) = self.inner_ref().countdown_wait_ms() else {
                    let mut msg = MSG::default();
                    let result = GetMessageW(&mut msg, None, 0, 0);
                    if result.0 <= 0 {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    continue;
                };
                let wait =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                if wait == WAIT_TIMEOUT {
                    countdown_poll(self.inner_mut());
                    continue;
                }
                // Drain a bounded batch, then poll: a message
                // flood must not starve the deadline either.
                let mut dispatched = 0u32;
                loop {
                    let mut msg = MSG::default();
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    if msg.message == WM_QUIT {
                        break 'outer;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    dispatched += 1;
                    if self.inner_ref().destroyed {
                        break 'outer;
                    }
                    if dispatched >= 64 {
                        break;
                    }
                }
                if dispatched == 0 {
                    // The wait signalled for a sent/paint/timer
                    // message already handled inside it; avoid
                    // spinning until the next boundary.
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                if self.inner_ref().countdown.is_active()
                    || self.inner_ref().state == FrameState::Countdown
                {
                    countdown_poll(self.inner_mut());
                }
            }
        }
    }
}

/// Cloneable, `Send` handle for driving the shell from another
/// thread. Every method goes through one shared queue drained
/// in call order on the frame thread (the window message only
/// wakes it), so no setter can overtake another — in
/// particular `set_toolbar_state` cannot be reordered against
/// `set_state`, `show`, `set_region_size` or `close`, which
/// previously posted directly while it queued. No shell state
/// is touched off-thread; posting to a destroyed window simply
/// fails and is ignored.
#[derive(Debug, Clone)]
pub struct FrameHandle {
    hwnd: isize,
    queue: CommandQueue,
}

// SAFETY: the handle is an HWND value plus a mutex queue.
// PostMessageW is documented thread-safe, and all state mutation
// happens in the window procedures on the owning thread.
unsafe impl Send for FrameHandle {}
unsafe impl Sync for FrameHandle {}

impl FrameHandle {
    fn post(&self, msg: u32, w: usize, l: isize) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut c_void), msg, WPARAM(w), LPARAM(l));
        }
    }

    fn command(&self, command: Command) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back(command);
        }
        self.post(WM_APP_COMMAND, 0, 0);
    }

    /// Show the shell and bring it topmost. With no region
    /// selected yet this starts the drag-select overlay.
    pub fn show(&self) {
        self.command(Command::Show { settings: false });
    }

    /// Set the displayed state (border colour, toolbar morph,
    /// rectangle visibility during encoding).
    pub fn set_state(&self, state: FrameState) {
        self.command(Command::SetState(state));
    }

    /// Set the toolbar morph state; equivalent to
    /// [`FrameHandle::set_state`] with the matching frame state.
    pub fn set_toolbar_state(&self, state: ToolbarState) {
        self.command(Command::SetToolbarState(state));
    }

    /// Set the region (clamped to its monitor); the applied
    /// region is reported back as `RegionChanged`.
    pub fn set_region(&self, region: Region) {
        self.command(Command::SetRegion(region));
    }

    /// Resize the region to `width`×`height`, centred on its
    /// current centre and clamped to the monitor. Ignored while
    /// resize is locked; the applied size is reported back as
    /// `RegionChanged`.
    pub fn set_region_size(&self, width: u32, height: u32) {
        self.command(Command::SetRegionSize(width, height));
    }

    /// Seed/sync quick settings without emitting intents (the
    /// app's persisted values winning over the toolbar display).
    pub fn set_toolbar_settings(&self, settings: ToolbarSettings) {
        self.command(Command::SetSettings(settings));
    }

    /// Elapsed recording seconds for the toolbar clock and the
    /// rectangle corner tag. Push about once a second while
    /// recording; paused time is the app's to exclude.
    pub fn set_elapsed(&self, elapsed_secs: u64) {
        self.command(Command::SetElapsed(elapsed_secs));
    }

    /// Approximate finished file size range so far
    /// (`~1.2–2.4 MB`), or `None` to show a placeholder.
    pub fn set_size_estimate(&self, bytes: Option<(u64, u64)>) {
        self.command(Command::SetSizeEstimate(bytes));
    }

    /// Encoding progress 0.0–1.0, or `None` for indeterminate.
    /// Pair with `set_toolbar_state(ToolbarState::Encoding)`.
    pub fn set_encoding_progress(&self, progress: Option<f32>) {
        self.command(Command::SetEncodingProgress(progress));
    }

    /// Small non-modal message above the toolbar; replaces any
    /// current toast and hides itself after a few seconds.
    pub fn show_toast(&self, message: &str) {
        self.command(Command::Toast(message.to_string()));
    }

    /// Show/hide the welcome prompt above the toolbar.
    pub fn set_welcome_prompt(&self, show: bool) {
        self.command(Command::Welcome(show));
    }

    /// Show/hide the selection rectangle independently of state
    /// (encoding already hides it).
    pub fn set_selection_visible(&self, visible: bool) {
        self.command(Command::SelectionVisible(visible));
    }

    /// Start the dimmed drag-select overlay (re-select). Idle
    /// only; Esc restores the previous region.
    pub fn start_drag_select(&self) {
        self.command(Command::StartDragSelect);
    }

    /// Destroy the shell windows; the message loop then exits.
    pub fn close(&self) {
        self.command(Command::Close);
    }
}

impl Drop for FrameWindow {
    fn drop(&mut self) {
        self.close();
        unsafe {
            let inner = &*self.inner;
            for hwnd in [inner.hwnd_overlay, inner.hwnd_toolbar, inner.hwnd_selection] {
                if !hwnd.0.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            drop(Box::from_raw(self.inner));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_keys_convert_to_dib_pixel_order() {
        // Cyan clear key: COLORREF 0x00FFFF00 paints DIB pixel
        // 0x0000FFFF, which the alpha conversion must recognise.
        assert_eq!(CLEAR_KEY_PIXEL, 0x0000_FFFF);
        // Magenta background key has equal red/blue bytes, so it
        // is unchanged by the conversion.
        assert_eq!(KEY_COLOUR_PIXEL, KEY_COLOUR.0);
        assert_eq!(dib_pixel(rgb(1, 2, 3)), 0x0001_0203);
    }
}
