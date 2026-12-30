//! Windows probe: SetWindowRgn frame (border + toolbar, hollow interior)
//! over a click-counting target window, driven by real SendInput clicks.
//!
//! The interior is not part of the frame window at all (the region excludes
//! it), so clicks there should be delivered by the OS to the target window
//! underneath — the exact mechanism plan §5 relies on. HTTRANSPARENT is
//! deliberately not used (it only forwards within the same thread).

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, DeleteObject, GetStockObject, SetWindowRgn, BLACK_BRUSH, HBRUSH,
    HGDIOBJ, RGN_DIFF, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::common;

static TARGET_CLICKS: AtomicU32 = AtomicU32::new(0);
static FRAME_CLICKS: AtomicU32 = AtomicU32::new(0);

extern "system" fn target_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        TARGET_CLICKS.fetch_add(1, Ordering::SeqCst);
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

extern "system" fn frame_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        FRAME_CLICKS.fetch_add(1, Ordering::SeqCst);
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register(
    hinstance: HINSTANCE,
    name: &str,
    proc_: extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    brush: windows::Win32::Graphics::Gdi::GET_STOCK_OBJECT_FLAGS,
) -> Vec<u16> {
    let class_name = wide(name);
    let class = WNDCLASSW {
        lpfnWndProc: Some(proc_),
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: HBRUSH(unsafe { GetStockObject(brush) }.0),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&class) };
    assert!(atom != 0, "RegisterClassW({name}) failed");
    class_name
}

fn create(
    hinstance: HINSTANCE,
    class_name: &[u16],
    title: &str,
    ex_style: WINDOW_EX_STYLE,
    rect: (i32, i32, i32, i32),
) -> HWND {
    let title = wide(title);
    unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_VISIBLE,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            None,
            None,
            hinstance,
            None,
        )
    }
    .expect("CreateWindowExW failed")
}

/// Pump this thread's message queue for `ms` milliseconds.
fn pump(ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn mouse_input(x: i32, y: i32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    // SendInput absolute coordinates are normalized to 0..=65535 across the
    // virtual screen.
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(2);
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(2);
    let nx = ((x - vx) as f64 * 65535.0 / (vw - 1) as f64).round() as i32;
    let ny = ((y - vy) as f64 * 65535.0 / (vh - 1) as f64).round() as i32;
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Send one click. With `fast_entry`, the move from outside the frame, the
/// move to the point, and the click go out as a single SendInput batch with
/// no settle time (plan §4 fast-entry requirement). Returns events inserted.
fn click(x: i32, y: i32, fast_entry: bool) -> u32 {
    let mut batch = Vec::new();
    if fast_entry {
        let (ox, oy) = common::outside_point();
        batch.push(mouse_input(ox, oy, MOUSEEVENTF_MOVE));
        batch.push(mouse_input(x, y, MOUSEEVENTF_MOVE));
        batch.push(mouse_input(x, y, MOUSEEVENTF_LEFTDOWN));
        batch.push(mouse_input(x, y, MOUSEEVENTF_LEFTUP));
        let inserted = unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
        pump(10);
        inserted
    } else {
        batch.push(mouse_input(x, y, MOUSEEVENTF_MOVE));
        let mut inserted = unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
        pump(5);
        let batch = [
            mouse_input(x, y, MOUSEEVENTF_LEFTDOWN),
            mouse_input(x, y, MOUSEEVENTF_LEFTUP),
        ];
        inserted += unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
        pump(10);
        inserted
    }
}

fn private_memory_mb() -> f64 {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
    };
    if ok.is_ok() {
        counters.PrivateUsage as f64 / (1024.0 * 1024.0)
    } else {
        0.0
    }
}

pub fn run() -> i32 {
    let mut result = common::Result {
        platform: "windows",
        method: "sendinput",
        memory_kind: "private_bytes",
        ..Default::default()
    };

    unsafe {
        // Best-effort; CI desktops are typically 96 DPI anyway.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    result
        .notes
        .push(format!("primary screen {screen_w}x{screen_h} (CI desktop may be headless)"));

    let hinstance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null()) }
        .expect("GetModuleHandleW failed")
        .0);
    let target_class = register(hinstance, "CropLoopSpikeTarget", target_proc, WHITE_BRUSH);
    let frame_class = register(hinstance, "CropLoopSpikeFrame", frame_proc, BLACK_BRUSH);

    let target = create(hinstance, &target_class, "spike target", WINDOW_EX_STYLE(0), common::TARGET);
    // Frame is topmost and never activated by us; its region is the outer
    // rect minus the interior hole, leaving border + toolbar only.
    let frame = create(
        hinstance,
        &frame_class,
        "spike frame",
        WS_EX_TOPMOST | WS_EX_NOACTIVATE,
        common::FRAME,
    );
    unsafe {
        let outer = CreateRectRgn(0, 0, common::FRAME.2, common::FRAME.3);
        let (hx, hy, hw, hh) = common::hole();
        let hole = CreateRectRgn(
            hx - common::FRAME.0,
            hy - common::FRAME.1,
            hx - common::FRAME.0 + hw,
            hy - common::FRAME.1 + hh,
        );
        let region = CreateRectRgn(0, 0, 0, 0);
        CombineRgn(region, outer, hole, RGN_DIFF);
        // The system owns `region` after SetWindowRgn; free the temporaries.
        SetWindowRgn(frame, region, true);
        let _ = DeleteObject(HGDIOBJ(outer.0));
        let _ = DeleteObject(HGDIOBJ(hole.0));

        let _ = ShowWindow(target, SW_SHOW);
        let _ = ShowWindow(frame, SW_SHOW);
        let _ = SetWindowPos(frame, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        let _ = SetForegroundWindow(target);
    }
    pump(300);

    // Hit-test diagnostics before any clicking.
    let (hx, hy, hw, hh) = common::hole();
    let interior_center = (hx + hw / 2, hy + hh / 2);
    result.hit_test_interior_is_target =
        unsafe { WindowFromPoint(POINT { x: interior_center.0, y: interior_center.1 }) } == target;
    let bp = common::border_point();
    result.hit_test_border_is_frame =
        unsafe { WindowFromPoint(POINT { x: bp.0, y: bp.1 }) } == frame;
    let tp = common::toolbar_point();
    result.hit_test_toolbar_is_frame =
        unsafe { WindowFromPoint(POINT { x: tp.0, y: tp.1 }) } == frame;

    // 100 interior clicks: 50 normal, 50 fast-entry.
    let mut inserted_total = 0u32;
    for (i, (x, y)) in common::interior_points().into_iter().enumerate() {
        inserted_total += click(x, y, i >= 50);
        result.interior_clicks_sent += 1;
    }
    pump(200);
    result.interior_clicks_received_by_target = TARGET_CLICKS.load(Ordering::SeqCst);
    if inserted_total == 0 {
        result.notes.push(
            "SendInput inserted 0 events: input injection blocked in this session".into(),
        );
    }

    // Border + toolbar clicks must land on the frame.
    let frame_before = FRAME_CLICKS.load(Ordering::SeqCst);
    for _ in 0..10 {
        click(bp.0, bp.1, false);
        result.border_clicks_sent += 1;
    }
    pump(100);
    result.border_clicks_received_by_frame =
        FRAME_CLICKS.load(Ordering::SeqCst) - frame_before;

    let frame_before = FRAME_CLICKS.load(Ordering::SeqCst);
    for _ in 0..10 {
        click(tp.0, tp.1, false);
        result.toolbar_clicks_sent += 1;
    }
    pump(100);
    result.toolbar_clicks_received_by_frame =
        FRAME_CLICKS.load(Ordering::SeqCst) - frame_before;

    result.memory_mb = private_memory_mb();
    result.notes.push(
        "DPI drag/resize tearing and real-display behaviour are not proven by CI".into(),
    );

    unsafe {
        let _ = DestroyWindow(frame);
        let _ = DestroyWindow(target);
    }
    common::emit(&result)
}
