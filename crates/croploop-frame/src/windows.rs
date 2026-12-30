//! Windows frame: borderless always-on-top window shaped by
//! `SetWindowRgn` to border + toolbar only. The recorded interior
//! is excluded from the window region, so it is not part of the
//! window and clicks there are delivered by the OS to the app
//! underneath (Spike 1: 100/100 interior clicks, 1.62 MB).
//! `HTTRANSPARENT` is deliberately never used (it only forwards
//! within the same thread).
//!
//! Drag/resize are manual (mouse capture + `SetWindowPos`) rather
//! than `WM_NCHITTEST` sizing codes, so border clicks are visible
//! to the frame and resize-lock behaviour is fully ours.

use std::ffi::c_void;

use croploop_core::Region;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CombineRgn, CreateFontW, CreatePen, CreateRectRgn, CreateSolidBrush, DeleteObject,
    Ellipse, EndPaint, FillRect, GetMonitorInfoW, GetStockObject, InvalidateRect,
    MonitorFromWindow, Rectangle, ScreenToClient, SelectObject, SetBkMode, SetTextColor,
    SetWindowRgn, TextOutW, HBRUSH, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_BRUSH,
    PAINTSTRUCT, PS_SOLID, RGN_DIFF, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{
    apply_preset, clamp_region, hit_zone, resize_region, toolbar_layout, transition, window_rect,
    Edge, FrameCallback, FrameConfig, FrameError, FrameEvent, FrameIntent, FrameMetrics,
    FrameState, ToolbarButton, Zone, MIN_REGION, PRESETS, WM_APP_SHOW,
};

const WM_APP_APPLY_SIZE: u32 = WM_APP + 1;
/// [`FrameHandle::set_state`]: `wParam` carries the state code
/// (0 Idle, 1 Recording, 2 Paused). `WM_APP + 7` is
/// [`WM_APP_SHOW`], reserved for show/relaunch.
const WM_APP_SET_STATE: u32 = WM_APP + 2;
/// [`FrameHandle::close`]: destroy the frame window.
const WM_APP_CLOSE: u32 = WM_APP + 3;
/// [`FrameHandle::set_region_size`]: `wParam` = width, `lParam` =
/// height (physical px). Applied like a toolbar preset (clamped to
/// the work area, ignored while resize is locked) and reported
/// back as `RegionChanged`.
const WM_APP_SET_REGION_SIZE: u32 = WM_APP + 4;

fn state_code(state: FrameState) -> usize {
    match state {
        FrameState::Idle => 0,
        FrameState::Recording => 1,
        FrameState::Paused => 2,
    }
}

fn state_from_code(code: usize) -> Option<FrameState> {
    match code {
        0 => Some(FrameState::Idle),
        1 => Some(FrameState::Recording),
        2 => Some(FrameState::Paused),
        _ => None,
    }
}

/// Show without stealing focus and re-assert topmost. Runs on the
/// frame thread (from `WM_APP_SHOW` or [`FrameWindow::show`]).
fn show_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}
const EDIT_WIDTH_ID: usize = 101;
const EDIT_HEIGHT_ID: usize = 102;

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

struct Inner {
    region: Region,
    state: FrameState,
    metrics: FrameMetrics,
    callback: FrameCallback,
    edit_width: HWND,
    edit_height: HWND,
    orig_edit_proc: WNDPROC,
    drag: Option<Drag>,
    destroyed: bool,
}

impl Inner {
    fn emit(&mut self, intent: FrameIntent) {
        let event = FrameEvent {
            intent,
            region: self.region,
            state: self.state,
        };
        (self.callback)(event);
    }

    /// Validate + apply a state intent; emit only if valid.
    fn intent(&mut self, intent: FrameIntent) {
        if let Some(next) = transition(self.state, intent) {
            self.state = next;
            self.emit(intent);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn inner_ptr(hwnd: HWND) -> *mut Inner {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Inner }
}

/// Monitor work area (excludes taskbar) nearest the window.
fn work_area(hwnd: HWND) -> Region {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            return Region::new(
                r.left,
                r.top,
                (r.right - r.left) as u32,
                (r.bottom - r.top) as u32,
            );
        }
    }
    Region::new(0, 0, 1920, 1080)
}

/// Re-apply the hollow window region for the current size/metrics.
fn apply_shape(hwnd: HWND, inner: &Inner) {
    let window = window_rect(inner.region, inner.metrics);
    unsafe {
        let outer = CreateRectRgn(0, 0, window.width as i32, window.height as i32);
        let b = inner.metrics.border;
        let hole = CreateRectRgn(
            b,
            b + inner.metrics.toolbar,
            b + inner.region.width as i32,
            b + inner.metrics.toolbar + inner.region.height as i32,
        );
        let region = CreateRectRgn(0, 0, 0, 0);
        CombineRgn(region, outer, hole, RGN_DIFF);
        // System owns `region` after SetWindowRgn.
        SetWindowRgn(hwnd, region, true);
        let _ = DeleteObject(HGDIOBJ(outer.0));
        let _ = DeleteObject(HGDIOBJ(hole.0));
    }
}

/// Position the numeric edit boxes and sync their text (unless the
/// user is typing in one of them).
fn layout_edits(hwnd: HWND, inner: &Inner) {
    let window = window_rect(inner.region, inner.metrics);
    let edits: Vec<Region> = toolbar_layout(window.width as i32, inner.metrics, inner.state)
        .into_iter()
        .filter(|i| i.zone == Zone::SizeEdit)
        .map(|i| i.rect)
        .collect();
    if edits.len() != 2 {
        return;
    }
    unsafe {
        for (edit, rect, value) in [
            (inner.edit_width, edits[0], inner.region.width),
            (inner.edit_height, edits[1], inner.region.height),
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
            if GetFocus() != edit {
                let text = wide(&value.to_string());
                let _ = SetWindowTextW(edit, PCWSTR(text.as_ptr()));
            }
        }
    }
    let _ = hwnd;
}

/// Move/resize the OS window to match `inner.region`, reshape,
/// relayout edits, repaint.
fn sync_window(hwnd: HWND, inner: &Inner) {
    let window = window_rect(inner.region, inner.metrics);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            window.x,
            window.y,
            window.width as i32,
            window.height as i32,
            SWP_NOACTIVATE,
        );
    }
    apply_shape(hwnd, inner);
    layout_edits(hwnd, inner);
    unsafe {
        let _ = InvalidateRect(hwnd, None, true);
    }
}

fn state_color(state: FrameState) -> COLORREF {
    // COLORREF is 0x00BBGGRR.
    match state {
        FrameState::Idle => COLORREF(0x00D8_7A2E), // steel blue
        FrameState::Recording => COLORREF(0x002E_2EE0), // red
        FrameState::Paused => COLORREF(0x0000_A5F5), // amber/orange
    }
}

fn fill_rect(hdc: windows::Win32::Graphics::Gdi::HDC, rect: RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(hdc, &rect, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn draw_text(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    x: i32,
    y: i32,
    text: &str,
    color: COLORREF,
    height: i32,
    bold: bool,
) {
    unsafe {
        let face = wide("Segoe UI");
        let font = CreateFontW(
            height,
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
        );
        let old = SelectObject(hdc, HGDIOBJ(font.0));
        SetTextColor(hdc, color);
        SetBkMode(hdc, TRANSPARENT);
        let w = wide(text);
        let _ = TextOutW(hdc, x, y, &w[..w.len() - 1]);
        SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

fn paint(hwnd: HWND, inner: &Inner) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let window = window_rect(inner.region, inner.metrics);
        let (w, h) = (window.width as i32, window.height as i32);
        let m = inner.metrics;
        let color = state_color(inner.state);

        // Border + toolbar background in the state colour. The hole
        // is outside the window region, so filling the whole client
        // rect only paints border/toolbar.
        fill_rect(
            hdc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            color,
        );
        // Toolbar strip slightly darker for contrast with border.
        fill_rect(
            hdc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: m.toolbar,
            },
            COLORREF(0x002A_2420),
        );
        // Dual-contrast border: white outer line, black inner line
        // around the hole, state colour between (plan §3).
        let white = CreatePen(PS_SOLID, 2, COLORREF(0x00FF_FFFF));
        let old_pen = SelectObject(hdc, HGDIOBJ(white.0));
        let null_brush = HBRUSH(GetStockObject(NULL_BRUSH).0);
        let old_brush = SelectObject(hdc, HGDIOBJ(null_brush.0));
        let _ = Rectangle(hdc, 1, m.toolbar + 1, w - 1, h - 1);
        let black = CreatePen(PS_SOLID, 1, COLORREF(0x0000_0000));
        SelectObject(hdc, HGDIOBJ(black.0));
        let _ = Rectangle(
            hdc,
            m.border - 1,
            m.toolbar + m.border - 1,
            w - m.border + 1,
            h - m.border + 1,
        );
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        let _ = DeleteObject(HGDIOBJ(white.0));
        let _ = DeleteObject(HGDIOBJ(black.0));

        // Toolbar buttons (GDI-drawn, hit-tested via toolbar_layout).
        let layout = toolbar_layout(w, m, inner.state);
        let cy = m.toolbar / 2;
        for item in &layout {
            let r = item.rect;
            let cx = r.x + r.width as i32 / 2;
            let dim = COLORREF(0x0077_7777);
            let bright = COLORREF(0x00FF_FFFF);
            match item.zone {
                Zone::Button(ToolbarButton::Record) => {
                    let c = if inner.state == FrameState::Idle {
                        COLORREF(0x002E_2EE0)
                    } else {
                        dim
                    };
                    let brush = CreateSolidBrush(c);
                    let pen = CreatePen(PS_SOLID, 1, c);
                    let ob = SelectObject(hdc, HGDIOBJ(brush.0));
                    let op = SelectObject(hdc, HGDIOBJ(pen.0));
                    let rad = m.toolbar / 4;
                    let _ = Ellipse(hdc, cx - rad, cy - rad, cx + rad, cy + rad);
                    SelectObject(hdc, ob);
                    SelectObject(hdc, op);
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                    let _ = DeleteObject(HGDIOBJ(pen.0));
                }
                Zone::Button(ToolbarButton::Pause) => {
                    let c = if inner.state == FrameState::Idle {
                        dim
                    } else {
                        bright
                    };
                    let bw = (m.toolbar / 10).max(3);
                    let bh = m.toolbar / 3;
                    if inner.state == FrameState::Paused {
                        // Play triangle: resume.
                        draw_text(hdc, cx - bw, cy - bh / 2 - 2, "▶", c, bh + 4, true);
                    } else {
                        fill_rect(
                            hdc,
                            RECT {
                                left: cx - bw - 2,
                                top: cy - bh / 2,
                                right: cx - 2,
                                bottom: cy + bh / 2,
                            },
                            c,
                        );
                        fill_rect(
                            hdc,
                            RECT {
                                left: cx + 2,
                                top: cy - bh / 2,
                                right: cx + bw + 2,
                                bottom: cy + bh / 2,
                            },
                            c,
                        );
                    }
                }
                Zone::Button(ToolbarButton::Stop) => {
                    let c = if inner.state == FrameState::Idle {
                        dim
                    } else {
                        bright
                    };
                    let s = m.toolbar / 4;
                    fill_rect(
                        hdc,
                        RECT {
                            left: cx - s / 2 - 2,
                            top: cy - s / 2 - 2,
                            right: cx + s / 2 + 2,
                            bottom: cy + s / 2 + 2,
                        },
                        c,
                    );
                }
                Zone::Button(ToolbarButton::Cancel) => {
                    let c = if inner.state == FrameState::Idle {
                        dim
                    } else {
                        bright
                    };
                    draw_text(hdc, cx - 6, cy - m.toolbar / 4, "✕", c, m.toolbar / 2, true);
                }
                Zone::Button(ToolbarButton::Close) => {
                    draw_text(
                        hdc,
                        cx - 6,
                        cy - m.toolbar / 4,
                        "✕",
                        bright,
                        m.toolbar / 2,
                        false,
                    );
                }
                Zone::Preset(i) => {
                    let (pw, ph) = PRESETS[i];
                    let active = inner.region.width == pw && inner.region.height == ph;
                    draw_text(
                        hdc,
                        r.x + 4,
                        cy - m.toolbar / 5,
                        &format!("{pw}×{ph}"),
                        if active {
                            COLORREF(0x0000_D7FF)
                        } else {
                            bright
                        },
                        (m.toolbar as f64 * 0.42) as i32,
                        active,
                    );
                }
                _ => {}
            }
        }

        if inner.state.resize_locked() {
            // Explain the resize lock where presets normally sit.
            let x = m.border + (m.toolbar as f64 * 3.6) as i32;
            let label = match inner.state {
                FrameState::Recording => "● Recording — resize locked",
                _ => "❚❚ Paused — resize locked",
            };
            draw_text(
                hdc,
                x,
                cy - m.toolbar / 5,
                label,
                COLORREF(0x0000_A5F5),
                (m.toolbar as f64 * 0.42) as i32,
                true,
            );
        }
        // "×" between the numeric edits.
        let edits: Vec<Region> = layout
            .iter()
            .filter(|i| i.zone == Zone::SizeEdit)
            .map(|i| i.rect)
            .collect();
        if edits.len() == 2 {
            draw_text(
                hdc,
                edits[0].x + edits[0].width as i32 + 2,
                cy - m.toolbar / 5,
                "×",
                COLORREF(0x00FF_FFFF),
                (m.toolbar as f64 * 0.42) as i32,
                false,
            );
        }

        let _ = EndPaint(hwnd, &ps);
    }
}

fn cursor_for(zone: Zone, locked: bool) -> PCWSTR {
    match zone {
        Zone::Border(edge) if !locked => match edge {
            Edge::Left | Edge::Right => IDC_SIZEWE,
            Edge::Top | Edge::Bottom => IDC_SIZENS,
            Edge::TopLeft | Edge::BottomRight => IDC_SIZENWSE,
            Edge::TopRight | Edge::BottomLeft => IDC_SIZENESW,
        },
        Zone::Border(_) | Zone::Toolbar => IDC_SIZEALL,
        _ => IDC_ARROW,
    }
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

fn apply_numeric_size(hwnd: HWND, inner: &mut Inner) {
    let (Some(w), Some(h)) = (read_edit(inner.edit_width), read_edit(inner.edit_height)) else {
        layout_edits(hwnd, inner);
        return;
    };
    if inner.state.resize_locked() {
        layout_edits(hwnd, inner);
        return;
    }
    let region = Region::new(
        inner.region.x,
        inner.region.y,
        w.max(MIN_REGION.0),
        h.max(MIN_REGION.1),
    );
    inner.region = clamp_region(region, work_area(hwnd));
    sync_window(hwnd, inner);
    inner.emit(FrameIntent::RegionChanged);
}

extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_KEYDOWN && w.0 as u16 == VK_RETURN.0 {
            let parent = GetParent(hwnd).unwrap_or_default();
            let _ = PostMessageW(parent, WM_APP_APPLY_SIZE, WPARAM(0), LPARAM(0));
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

extern "system" fn frame_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = inner_ptr(hwnd);
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let inner = &mut *ptr;
        match msg {
            WM_PAINT => {
                paint(hwnd, inner);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                let x = (l.0 & 0xFFFF) as i16 as i32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
                let window = window_rect(inner.region, inner.metrics);
                let zone = hit_zone((x, y), window, inner.metrics, inner.state);
                match zone {
                    Zone::Button(button) => {
                        let intent = match button {
                            ToolbarButton::Record => FrameIntent::Record,
                            ToolbarButton::Pause => {
                                if inner.state == FrameState::Paused {
                                    FrameIntent::Resume
                                } else {
                                    FrameIntent::Pause
                                }
                            }
                            ToolbarButton::Stop => FrameIntent::Stop,
                            ToolbarButton::Cancel => FrameIntent::Cancel,
                            ToolbarButton::Close => FrameIntent::Close,
                        };
                        let before = inner.state;
                        inner.intent(intent);
                        if intent == FrameIntent::Close {
                            let _ = DestroyWindow(hwnd);
                        } else if inner.state != before {
                            sync_window(hwnd, inner);
                        }
                    }
                    Zone::Preset(i) => {
                        inner.region = apply_preset(inner.region, PRESETS[i], work_area(hwnd));
                        sync_window(hwnd, inner);
                        inner.emit(FrameIntent::RegionChanged);
                    }
                    Zone::Border(edge) => {
                        inner.emit(FrameIntent::FrameClicked);
                        let mode = if inner.state.resize_locked() {
                            DragMode::Move
                        } else {
                            DragMode::Resize(edge)
                        };
                        let mut cursor = POINT::default();
                        let _ = GetCursorPos(&mut cursor);
                        inner.drag = Some(Drag {
                            mode,
                            start_cursor: cursor,
                            start_region: inner.region,
                        });
                        SetCapture(hwnd);
                    }
                    Zone::Toolbar => {
                        inner.emit(FrameIntent::FrameClicked);
                        let mut cursor = POINT::default();
                        let _ = GetCursorPos(&mut cursor);
                        inner.drag = Some(Drag {
                            mode: DragMode::Move,
                            start_cursor: cursor,
                            start_region: inner.region,
                        });
                        SetCapture(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some(drag) = inner.drag {
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    let dx = cursor.x - drag.start_cursor.x;
                    let dy = cursor.y - drag.start_cursor.y;
                    let region = match drag.mode {
                        DragMode::Move => Region::new(
                            drag.start_region.x + dx,
                            drag.start_region.y + dy,
                            drag.start_region.width,
                            drag.start_region.height,
                        ),
                        DragMode::Resize(edge) => resize_region(drag.start_region, edge, dx, dy),
                    };
                    let clamped = clamp_region(region, work_area(hwnd));
                    if clamped != inner.region {
                        inner.region = clamped;
                        sync_window(hwnd, inner);
                        inner.emit(FrameIntent::RegionChanged);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if inner.drag.take().is_some() {
                    let _ = ReleaseCapture();
                    layout_edits(hwnd, inner);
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
                if let Ok(hcursor) =
                    LoadCursorW(None, cursor_for(zone, inner.state.resize_locked()))
                {
                    SetCursor(hcursor);
                }
                LRESULT(1)
            }
            WM_KEYDOWN if w.0 as u16 == VK_ESCAPE.0 => {
                if inner.state == FrameState::Idle {
                    inner.intent(FrameIntent::Close);
                    let _ = DestroyWindow(hwnd);
                } else {
                    inner.intent(FrameIntent::Cancel);
                    sync_window(hwnd, inner);
                }
                LRESULT(0)
            }
            WM_APP_APPLY_SIZE => {
                apply_numeric_size(hwnd, inner);
                let _ = SetFocus(hwnd);
                LRESULT(0)
            }
            WM_COMMAND => {
                // Numeric edits losing focus apply the size.
                let code = (w.0 >> 16) & 0xFFFF;
                let id = w.0 & 0xFFFF;
                if code == EN_KILLFOCUS as usize && (id == EDIT_WIDTH_ID || id == EDIT_HEIGHT_ID) {
                    apply_numeric_size(hwnd, inner);
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let dpi = (w.0 & 0xFFFF) as u32;
                inner.metrics = FrameMetrics::for_dpi(dpi);
                // Keep the recorded region size; border/toolbar scale.
                inner.region = clamp_region(inner.region, work_area(hwnd));
                sync_window(hwnd, inner);
                LRESULT(0)
            }
            WM_APP_SHOW => {
                // FrameHandle::show, or a second process relaunching
                // (single-instance handoff): show + bring topmost.
                // wParam 1 = relaunch asked for settings/help too.
                show_window(hwnd);
                if w.0 == 1 {
                    inner.emit(FrameIntent::OpenSettings);
                }
                LRESULT(0)
            }
            WM_APP_SET_STATE => {
                if let Some(state) = state_from_code(w.0) {
                    inner.state = state;
                    sync_window(hwnd, inner);
                }
                LRESULT(0)
            }
            WM_APP_SET_REGION_SIZE => {
                // Main-window resolution preset: same path as a
                // toolbar preset click. Resize stays locked while
                // recording/paused, exactly as on the toolbar.
                if !inner.state.resize_locked() && w.0 > 0 && l.0 > 0 {
                    inner.region =
                        apply_preset(inner.region, (w.0 as u32, l.0 as u32), work_area(hwnd));
                    sync_window(hwnd, inner);
                    inner.emit(FrameIntent::RegionChanged);
                }
                LRESULT(0)
            }
            WM_APP_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                inner.destroyed = true;
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

/// Native Windows frame window. Single-threaded: create, show and
/// run the message loop on the same thread (the app's main thread).
pub struct FrameWindow {
    hwnd: HWND,
    inner: *mut Inner,
    // Tied to the creating thread's message queue: !Send + !Sync.
    _thread: std::marker::PhantomData<*mut ()>,
}

impl FrameWindow {
    pub fn new(config: FrameConfig, callback: FrameCallback) -> Result<Self, FrameError> {
        unsafe {
            // Per-monitor DPI awareness V2 (plan §5). Best-effort:
            // fails harmlessly if the manifest already set it.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            let hinstance = HINSTANCE(
                GetModuleHandleW(PCWSTR::null())
                    .map_err(|e| FrameError::Os(e.to_string()))?
                    .0,
            );
            let class_name = wide("CropLoopFrame");
            let class = WNDCLASSW {
                lpfnWndProc: Some(frame_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            // Ignore "class already exists" on re-creation.
            let _ = RegisterClassW(&class);

            let inner = Box::into_raw(Box::new(Inner {
                region: config.region,
                state: config.state,
                metrics: FrameMetrics::default(),
                callback,
                edit_width: HWND::default(),
                edit_height: HWND::default(),
                orig_edit_proc: None,
                drag: None,
                destroyed: false,
            }));

            let window = window_rect(config.region, FrameMetrics::default());
            let title = wide("CropLoop");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                window.x,
                window.y,
                window.width as i32,
                window.height as i32,
                None,
                None,
                hinstance,
                None,
            )
            .map_err(|e| {
                drop(Box::from_raw(inner));
                FrameError::Os(e.to_string())
            })?;

            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner as isize);
            let inner_ref = &mut *inner;
            inner_ref.metrics = FrameMetrics::for_dpi(GetDpiForWindow(hwnd));
            inner_ref.region = clamp_region(inner_ref.region, work_area(hwnd));

            // Numeric size edit boxes (native child controls in the
            // toolbar strip, inside the window region).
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
                        | WS_VISIBLE
                        | WS_BORDER
                        | WINDOW_STYLE(ES_NUMBER as u32)
                        | WINDOW_STYLE(ES_CENTER as u32),
                    0,
                    0,
                    10,
                    10,
                    hwnd,
                    HMENU(id as *mut c_void),
                    hinstance,
                    None,
                )
                .map_err(|e| FrameError::Os(e.to_string()))?;
                *slot = edit;
                let orig = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
                if inner_ref.orig_edit_proc.is_none() && orig != 0 {
                    inner_ref.orig_edit_proc = std::mem::transmute::<isize, WNDPROC>(orig);
                }
            }

            sync_window(hwnd, inner_ref);
            Ok(Self {
                hwnd,
                inner,
                _thread: std::marker::PhantomData,
            })
        }
    }

    pub fn show(&self) {
        // Show without stealing focus from the app being recorded.
        show_window(self.hwnd);
    }

    /// Cross-thread handle to this frame. The window itself stays
    /// owned by the thread running its message loop; the handle
    /// only posts messages to it.
    pub fn handle(&self) -> FrameHandle {
        FrameHandle {
            hwnd: self.hwnd.0 as isize,
        }
    }

    fn inner(&self) -> &Inner {
        unsafe { &*self.inner }
    }

    fn inner_mut(&mut self) -> &mut Inner {
        unsafe { &mut *self.inner }
    }

    pub fn region(&self) -> Region {
        self.inner().region
    }

    pub fn state(&self) -> FrameState {
        self.inner().state
    }

    pub fn set_region(&mut self, region: Region) {
        let region = clamp_region(region, work_area(self.hwnd));
        self.inner_mut().region = region;
        sync_window(self.hwnd, self.inner());
    }

    pub fn set_state(&mut self, state: FrameState) {
        self.inner_mut().state = state;
        sync_window(self.hwnd, self.inner());
    }

    pub fn close(&mut self) {
        if !self.inner().destroyed {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    /// Raw HWND as isize (self-test hit-test checks).
    pub fn raw_handle(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Blocking message loop; returns when the frame is closed.
    pub fn run_message_loop(&mut self) {
        unsafe {
            let mut msg = MSG::default();
            loop {
                let result = GetMessageW(&mut msg, None, 0, 0);
                if result.0 <= 0 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if self.inner().destroyed {
                    break;
                }
            }
        }
    }
}

/// Cloneable, `Send` handle for driving the frame from another
/// thread (M4 controller). Every method is a `PostMessageW` to the
/// frame window, handled in its wndproc on the frame thread, so no
/// frame state is ever touched off-thread. Posting to a destroyed
/// window simply fails and is ignored.
#[derive(Debug, Clone, Copy)]
pub struct FrameHandle {
    hwnd: isize,
}

// SAFETY: the handle is just an HWND value. PostMessageW is
// documented thread-safe, and all state mutation happens in the
// wndproc on the owning thread.
unsafe impl Send for FrameHandle {}
unsafe impl Sync for FrameHandle {}

impl FrameHandle {
    fn post(&self, msg: u32, w: usize) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut c_void), msg, WPARAM(w), LPARAM(0));
        }
    }

    /// Show the frame (`SW_SHOWNOACTIVATE`) and bring it topmost.
    pub fn show(&self) {
        self.post(WM_APP_SHOW, 0);
    }

    /// Set the displayed state; the wndproc updates the inner state
    /// and re-syncs the window (border colour, toolbar, edit boxes).
    pub fn set_state(&self, state: FrameState) {
        self.post(WM_APP_SET_STATE, state_code(state));
    }

    /// Resize the region to `width`×`height` at its current
    /// origin (main-window resolution preset). The wndproc clamps
    /// to the work area, ignores it while resize is locked, and
    /// emits `RegionChanged` with the size actually applied.
    pub fn set_region_size(&self, width: u32, height: u32) {
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd as *mut c_void),
                WM_APP_SET_REGION_SIZE,
                WPARAM(width as usize),
                LPARAM(height as isize),
            );
        }
    }

    /// Destroy the frame window; its message loop then exits.
    pub fn close(&self) {
        self.post(WM_APP_CLOSE, 0);
    }
}

impl Drop for FrameWindow {
    fn drop(&mut self) {
        self.close();
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(self.inner));
        }
    }
}
