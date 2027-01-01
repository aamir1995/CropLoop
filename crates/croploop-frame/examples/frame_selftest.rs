//! Frame self-test: Spike 1 click test against the *product*
//! frame. A click-counting target window sits under the frame;
//! 100 interior clicks (50 normal + 50 fast-entry teleport+click)
//! must all reach the target, border/toolbar clicks must land on
//! the frame, a 3 s delayed start must count down and emit
//! `Record` (beta.3 hardware regression: it stuck on
//! "Recording in 3…"), peak working set ≤60 MB, cold start to
//! frame ≤1 s. Prints a JSON verdict; exit 0 pass, 1 fail,
//! 2 unsupported.
//!
//! The test must never hang CI: a watchdog thread force-exits
//! the process if the run exceeds its budget (e.g. a synthetic
//! click lands on a toolbar menu control and `TrackPopupMenu`
//! waits modally for input that will never come, or a paint /
//! message flood starves the pump), every pump is bounded by
//! both time and dispatched-message count, and phase markers go
//! to stderr so a stuck run shows where it stopped.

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
        hit_zone, interior_inset, toolbar_layout, window_rect, FrameConfig, FrameIntent,
        FrameMetrics, FrameState, FrameWindow, ToolbarControl, ToolbarDisplay, ToolbarSettings,
        Zone,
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
    static RECORD_INTENTS: AtomicU32 = AtomicU32::new(0);

    // Target 800x600 at (100,100); selection region 484x384 at
    // (214,214), so the selection window (region plus border
    // ring) sits at (200,200) at 96 DPI.
    const TARGET: (i32, i32, i32, i32) = (100, 100, 800, 600);
    const REGION: Region = Region {
        x: 214,
        y: 214,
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

    /// Hard ceiling for one pump: a handler that keeps posting
    /// or invalidating (paint flood) must not starve the pump
    /// deadline, which is also re-checked inside the drain loop.
    const MAX_PUMP_MESSAGES: u32 = 10_000;

    fn pump(ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut dispatched = 0u32;
        loop {
            let mut msg = MSG::default();
            while dispatched < MAX_PUMP_MESSAGES
                && unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool()
            {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                dispatched += 1;
                if Instant::now() >= deadline {
                    break;
                }
            }
            if Instant::now() >= deadline || dispatched >= MAX_PUMP_MESSAGES {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whole-run budget. A healthy run finishes in a few seconds
    /// (fixed click counts, bounded pumps); 60 s is generous
    /// headroom for a loaded CI machine while still failing
    /// fast instead of eating the job timeout. The watchdog runs
    /// on its own thread, so it fires even when the main thread
    /// is blocked inside a modal menu loop or a window proc.
    const WATCHDOG: Duration = Duration::from_secs(60);

    fn start_watchdog() {
        std::thread::spawn(|| {
            std::thread::sleep(WATCHDOG);
            eprintln!(
                "[frame_selftest] watchdog: exceeded {}s, force-exiting",
                WATCHDOG.as_secs()
            );
            println!(
                "{{\"test\": \"m2-frame-selftest\", \"platform\": \"windows\", \
                 \"passed\": false, \"error\": \"watchdog timeout\"}}"
            );
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        });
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
        start_watchdog();
        eprintln!("[frame_selftest] start");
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
                    // Delayed start armed for the countdown
                    // phase at the end of the run.
                    settings: ToolbarSettings {
                        delay_secs: 3,
                        ..ToolbarSettings::default()
                    },
                    ..FrameConfig::default()
                },
                Box::new(|event| match event.intent {
                    FrameIntent::FrameClicked => {
                        FRAME_CLICKS.fetch_add(1, Ordering::SeqCst);
                    }
                    FrameIntent::Record => {
                        RECORD_INTENTS.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }),
            )
            .expect("product frame");
            frame.show();
            eprintln!("[frame_selftest] frame shown");
            pump(100);
            let cold_start_ms = start.elapsed().as_millis() as u64;
            let _ = SetForegroundWindow(target);
            pump(200);

            let frame_hwnd = HWND(frame.raw_handle() as *mut std::ffi::c_void);
            let metrics =
                FrameMetrics::for_dpi(windows::Win32::UI::HiDpi::GetDpiForWindow(frame_hwnd));
            let window = window_rect(REGION, metrics);

            // Hit-test diagnostics.
            let center = POINT {
                x: REGION.x + REGION.width as i32 / 2,
                y: REGION.y + REGION.height as i32 / 2,
            };
            let hit_interior = WindowFromPoint(center) == target;
            // Border ring, clear of the handles and corner tag.
            let border_point = (window.x + 4, window.y + 80);
            let hit_border = WindowFromPoint(POINT {
                x: border_point.0,
                y: border_point.1,
            }) == frame_hwnd;
            // Toolbar point: centre of the drag handle in the
            // separate floating toolbar window.
            let toolbar_hwnd = HWND(frame.toolbar_raw_handle() as *mut std::ffi::c_void);
            let mut toolbar_rect = windows::Win32::Foundation::RECT::default();
            let _ = GetWindowRect(toolbar_hwnd, &mut toolbar_rect);
            let layout = toolbar_layout(
                croploop_frame::ToolbarState::Idle,
                &ToolbarSettings::default(),
                REGION,
                &ToolbarDisplay::default(),
                FrameMetrics::for_dpi(windows::Win32::UI::HiDpi::GetDpiForWindow(toolbar_hwnd)),
            );
            let drag = layout.item(ToolbarControl::Drag).expect("drag handle").rect;
            let toolbar_point = (
                toolbar_rect.left + drag.x + drag.width as i32 / 2,
                toolbar_rect.top + drag.y + drag.height as i32 / 2,
            );
            let hit_toolbar = WindowFromPoint(POINT {
                x: toolbar_point.0,
                y: toolbar_point.1,
            }) == toolbar_hwnd;

            eprintln!("[frame_selftest] interior clicks");
            // 100 interior clicks: 50 normal, 50 fast-entry.
            // The inset is derived from the scaled handle/pill
            // dimensions (at 192 DPI the 52 px handle hit target
            // reaches 26 px into the interior, so a fixed inset
            // would land on the frame), and every grid point is
            // verified Interior before clicking.
            let inset = interior_inset(metrics);
            let mut interior_points = 0u32;
            let mut sent = 0u32;
            for row in 0..10 {
                for col in 0..10 {
                    let x = REGION.x + inset + (REGION.width as i32 - 2 * inset) * col / 9;
                    let y = REGION.y + inset + (REGION.height as i32 - 2 * inset) * row / 9;
                    if hit_zone(
                        (x - window.x, y - window.y),
                        window,
                        metrics,
                        FrameState::Idle,
                    ) == Zone::Interior
                    {
                        interior_points += 1;
                    }
                    click(x, y, sent >= 50);
                    sent += 1;
                }
            }
            pump(200);
            let interior_received = TARGET_CLICKS.load(Ordering::SeqCst);

            eprintln!("[frame_selftest] border clicks");
            // Border + toolbar clicks must land on the frame.
            let before = FRAME_CLICKS.load(Ordering::SeqCst);
            for _ in 0..10 {
                click(border_point.0, border_point.1, false);
            }
            pump(100);
            let border_received = FRAME_CLICKS.load(Ordering::SeqCst) - before;
            eprintln!("[frame_selftest] toolbar clicks");
            let before = FRAME_CLICKS.load(Ordering::SeqCst);
            for _ in 0..10 {
                click(toolbar_point.0, toolbar_point.1, false);
            }
            pump(100);
            let toolbar_received = FRAME_CLICKS.load(Ordering::SeqCst) - before;

            // Delayed start: click Record with the 3 s delay
            // armed; no Record intent may fire immediately, and
            // exactly one must arrive once the countdown
            // elapses (generous ceiling for a loaded CI box).
            eprintln!("[frame_selftest] delayed-start countdown");
            let mut toolbar_rect = windows::Win32::Foundation::RECT::default();
            let _ = GetWindowRect(toolbar_hwnd, &mut toolbar_rect);
            let record = layout
                .item(ToolbarControl::Record)
                .expect("record control")
                .rect;
            let record_point = (
                toolbar_rect.left + record.x + record.width as i32 / 2,
                toolbar_rect.top + record.y + record.height as i32 / 2,
            );
            click(record_point.0, record_point.1, false);
            pump(500);
            let countdown_held = RECORD_INTENTS.load(Ordering::SeqCst) == 0;
            let countdown_deadline = Instant::now() + Duration::from_secs(8);
            while RECORD_INTENTS.load(Ordering::SeqCst) == 0 && Instant::now() < countdown_deadline
            {
                pump(250);
            }
            let countdown_started = RECORD_INTENTS.load(Ordering::SeqCst) == 1;

            let memory_mb = peak_working_set_mb();
            let passed = interior_points == 100
                && interior_received == 100
                && border_received == 10
                && toolbar_received == 10
                && countdown_held
                && countdown_started
                && memory_mb <= 60.0
                && cold_start_ms <= 1000;
            println!(
                "{{\n  \"test\": \"m2-frame-selftest\",\n  \"platform\": \"windows\",\n  \"passed\": {passed},\n  \"interior_clicks_sent\": 100,\n  \"interior_points_clear_of_frame\": {interior_points},\n  \"interior_clicks_received_by_target\": {interior_received},\n  \"border_clicks_received_by_frame\": {border_received},\n  \"toolbar_clicks_received_by_frame\": {toolbar_received},\n  \"countdown_held_before_deadline\": {countdown_held},\n  \"countdown_reached_recording\": {countdown_started},\n  \"hit_test_interior_is_target\": {hit_interior},\n  \"hit_test_border_is_frame\": {hit_border},\n  \"hit_test_toolbar_is_frame\": {hit_toolbar},\n  \"peak_working_set_mb\": {memory_mb:.2},\n  \"memory_budget_mb\": 60,\n  \"cold_start_ms\": {cold_start_ms},\n  \"cold_start_budget_ms\": 1000\n}}"
            );
            eprintln!("[frame_selftest] done, passed={passed}");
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
