//! M2 frame self-test: Spike 1 click test against the *product*
//! frame. A click-counting target window sits under the frame;
//! 100 interior clicks (50 normal + 50 fast-entry teleport+click)
//! must all reach the target, border/toolbar clicks must land on
//! the frame, peak working set ≤60 MB, cold start to frame ≤1 s.
//! Prints a JSON verdict; exit 0 pass, 1 fail, 2 unsupported.

#[cfg(not(windows))]
fn main() {
    println!("{{\"platform\": \"unsupported\", \"passed\": false}}");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use croploop_core::Region;
    use croploop_frame::{
        toolbar_layout, window_rect, FrameConfig, FrameIntent, FrameMetrics, FrameState,
        FrameWindow, Zone,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetStockObject, HBRUSH, WHITE_BRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    static TARGET_CLICKS: AtomicU32 = AtomicU32::new(0);
    static FRAME_CLICKS: AtomicU32 = AtomicU32::new(0);

    // Same geometry as Spike 1: target 800x600 at (100,100), frame
    // outer 500x440 at (200,180) => region 484x384 at (208,228).
    const TARGET: (i32, i32, i32, i32) = (100, 100, 800, 600);
    const REGION: Region = Region {
        x: 208,
        y: 228,
        width: 484,
        height: 384,
    };

    extern "system" fn target_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_LBUTTONDOWN {
            TARGET_CLICKS.fetch_add(1, Ordering::SeqCst);
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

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

    fn mouse_input(
        x: i32,
        y: i32,
        flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    ) -> INPUT {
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

    fn click(x: i32, y: i32, fast_entry: bool) {
        if fast_entry {
            // Teleport from outside + click in one batch (plan §4).
            let batch = [
                mouse_input(40, 40, MOUSEEVENTF_MOVE),
                mouse_input(x, y, MOUSEEVENTF_MOVE),
                mouse_input(x, y, MOUSEEVENTF_LEFTDOWN),
                mouse_input(x, y, MOUSEEVENTF_LEFTUP),
            ];
            unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
            pump(10);
        } else {
            let batch = [mouse_input(x, y, MOUSEEVENTF_MOVE)];
            unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
            pump(5);
            let batch = [
                mouse_input(x, y, MOUSEEVENTF_LEFTDOWN),
                mouse_input(x, y, MOUSEEVENTF_LEFTUP),
            ];
            unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
            pump(10);
        }
    }

    fn peak_working_set_mb() -> f64 {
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
            counters.PeakWorkingSetSize as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }

    pub fn run() -> i32 {
        let start = Instant::now();
        unsafe {
            let hinstance = HINSTANCE(
                GetModuleHandleW(PCWSTR::null())
                    .expect("GetModuleHandleW")
                    .0,
            );
            let class_name = wide("CropLoopSelftestTarget");
            let class = WNDCLASSW {
                lpfnWndProc: Some(target_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&class);
            let title = wide("selftest target");
            let target = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_VISIBLE,
                TARGET.0,
                TARGET.1,
                TARGET.2,
                TARGET.3,
                None,
                None,
                hinstance,
                None,
            )
            .expect("target window");

            let mut frame = FrameWindow::new(
                FrameConfig {
                    region: REGION,
                    state: FrameState::Idle,
                },
                Box::new(|event| {
                    if event.intent == FrameIntent::FrameClicked {
                        FRAME_CLICKS.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            )
            .expect("product frame");
            frame.show();
            pump(100);
            let cold_start_ms = start.elapsed().as_millis() as u64;
            let _ = SetForegroundWindow(target);
            pump(200);

            let metrics = FrameMetrics::default();
            let window = window_rect(REGION, metrics);
            let frame_hwnd = HWND(frame.raw_handle() as *mut std::ffi::c_void);

            // Hit-test diagnostics.
            let center = POINT {
                x: REGION.x + REGION.width as i32 / 2,
                y: REGION.y + REGION.height as i32 / 2,
            };
            let hit_interior = WindowFromPoint(center) == target;
            let border_point = (
                window.x + metrics.border / 2,
                window.y + window.height as i32 / 2,
            );
            let hit_border = WindowFromPoint(POINT {
                x: border_point.0,
                y: border_point.1,
            }) == frame_hwnd;
            // Toolbar point: centre of a plain Toolbar gap zone.
            let layout = toolbar_layout(window.width as i32, metrics, FrameState::Idle);
            let mut toolbar_point = (
                window.x + window.width as i32 / 2,
                window.y + metrics.toolbar / 2,
            );
            // Find a gap: scan x for Zone::Toolbar.
            for x in 0..window.width as i32 {
                if croploop_frame::hit_zone(
                    (x, metrics.toolbar / 2),
                    window,
                    metrics,
                    FrameState::Idle,
                ) == Zone::Toolbar
                {
                    toolbar_point = (window.x + x, window.y + metrics.toolbar / 2);
                    break;
                }
            }
            let _ = layout;
            let hit_toolbar = WindowFromPoint(POINT {
                x: toolbar_point.0,
                y: toolbar_point.1,
            }) == frame_hwnd;

            // 100 interior clicks: 50 normal, 50 fast-entry.
            let mut sent = 0u32;
            for row in 0..10 {
                for col in 0..10 {
                    let x = REGION.x + 4 + (REGION.width as i32 - 8) * col / 9;
                    let y = REGION.y + 4 + (REGION.height as i32 - 8) * row / 9;
                    click(x, y, sent >= 50);
                    sent += 1;
                }
            }
            pump(200);
            let interior_received = TARGET_CLICKS.load(Ordering::SeqCst);

            // Border + toolbar clicks must land on the frame.
            let before = FRAME_CLICKS.load(Ordering::SeqCst);
            for _ in 0..10 {
                click(border_point.0, border_point.1, false);
            }
            pump(100);
            let border_received = FRAME_CLICKS.load(Ordering::SeqCst) - before;
            let before = FRAME_CLICKS.load(Ordering::SeqCst);
            for _ in 0..10 {
                click(toolbar_point.0, toolbar_point.1, false);
            }
            pump(100);
            let toolbar_received = FRAME_CLICKS.load(Ordering::SeqCst) - before;

            let memory_mb = peak_working_set_mb();
            let passed = interior_received == 100
                && border_received == 10
                && toolbar_received == 10
                && memory_mb <= 60.0
                && cold_start_ms <= 1000;
            println!(
                "{{\n  \"test\": \"m2-frame-selftest\",\n  \"platform\": \"windows\",\n  \"passed\": {passed},\n  \"interior_clicks_sent\": 100,\n  \"interior_clicks_received_by_target\": {interior_received},\n  \"border_clicks_received_by_frame\": {border_received},\n  \"toolbar_clicks_received_by_frame\": {toolbar_received},\n  \"hit_test_interior_is_target\": {hit_interior},\n  \"hit_test_border_is_frame\": {hit_border},\n  \"hit_test_toolbar_is_frame\": {hit_toolbar},\n  \"peak_working_set_mb\": {memory_mb:.2},\n  \"memory_budget_mb\": 60,\n  \"cold_start_ms\": {cold_start_ms},\n  \"cold_start_budget_ms\": 1000\n}}"
            );
            frame.close();
            let _ = DestroyWindow(target);
            if passed {
                0
            } else {
                1
            }
        }
    }
}
