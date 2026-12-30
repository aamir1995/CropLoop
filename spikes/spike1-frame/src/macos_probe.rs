//! macOS probe: four border windows + toolbar window over a target window,
//! driven by synthesized CGEvent clicks counted via a local event monitor.
//!
//! There is no hollow-interior window on macOS in this design: the interior
//! simply has no window over it, so clicks should reach the target beneath.
//! If CGEvent posting is permission-blocked (possible in CI, where the
//! runner has no Accessibility grant), no events arrive at all; the probe
//! then falls back to window-at-point hit testing and says so in the JSON
//! (`method: "hit_test_fallback"`), which proves the window geometry but
//! not end-to-end click delivery.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventMask, NSFloatingWindowLevel, NSScreen, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize};

use crate::common;

// CGEvent posting via the C API directly (avoids another binding crate).
#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        event_type: u32,
        point: CGPoint,
        button: u32,
    ) -> *mut c_void;
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CFRelease(cf: *mut c_void);
}

const CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const CG_EVENT_MOUSE_MOVED: u32 = 5;
const CG_HID_EVENT_TAP: u32 = 0;
const CG_MOUSE_BUTTON_LEFT: u32 = 0;

fn post_mouse(event_type: u32, x: i32, y: i32) {
    // CGEvent coordinates are top-left origin: same space as common:: geometry.
    let point = CGPoint {
        x: x as f64,
        y: y as f64,
    };
    unsafe {
        let event = CGEventCreateMouseEvent(
            std::ptr::null_mut(),
            event_type,
            point,
            CG_MOUSE_BUTTON_LEFT,
        );
        if !event.is_null() {
            CGEventPost(CG_HID_EVENT_TAP, event);
            CFRelease(event);
        }
    }
}

/// Dispatch pending app events for `ms` milliseconds. Local event monitors
/// fire from NSApplication.sendEvent, so pumping the run loop alone is not
/// enough; pull events off the app queue explicitly.
fn pump(app: &NSApplication, ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let until = NSDate::dateWithTimeIntervalSinceNow(0.005);
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&until),
            unsafe { NSDefaultRunLoopMode },
            true,
        ) {
            app.sendEvent(&event);
        }
        if Instant::now() >= deadline {
            break;
        }
    }
}

fn click(app: &NSApplication, x: i32, y: i32, fast_entry: bool) {
    if fast_entry {
        // Teleport in from outside and click with no settle time (§4).
        let (ox, oy) = common::outside_point();
        post_mouse(CG_EVENT_MOUSE_MOVED, ox, oy);
        post_mouse(CG_EVENT_MOUSE_MOVED, x, y);
        post_mouse(CG_EVENT_LEFT_MOUSE_DOWN, x, y);
        post_mouse(CG_EVENT_LEFT_MOUSE_UP, x, y);
    } else {
        post_mouse(CG_EVENT_MOUSE_MOVED, x, y);
        pump(app, 5);
        post_mouse(CG_EVENT_LEFT_MOUSE_DOWN, x, y);
        post_mouse(CG_EVENT_LEFT_MOUSE_UP, x, y);
    }
    pump(app, 10);
}

fn make_window(
    mtm: MainThreadMarker,
    rect_top_left: (i32, i32, i32, i32),
    screen_h: f64,
    color: &NSColor,
    floating: bool,
) -> objc2::rc::Retained<NSWindow> {
    let (x, y, w, h) = rect_top_left;
    // NSWindow frames are bottom-left origin; common:: geometry is top-left.
    let ns_rect = NSRect::new(
        NSPoint::new(x as f64, screen_h - (y + h) as f64),
        NSSize::new(w as f64, h as f64),
    );
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            ns_rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setBackgroundColor(Some(color));
    window.setOpaque(true);
    window.setHasShadow(false);
    // SAFETY: we keep the Retained<NSWindow> alive for the probe's life.
    unsafe { window.setReleasedWhenClosed(false) };
    if floating {
        window.setLevel(NSFloatingWindowLevel);
    }
    window.orderFrontRegardless();
    window
}

fn peak_rss_mb() -> f64 {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0 {
            // ru_maxrss is in bytes on macOS (kilobytes on Linux).
            usage.ru_maxrss as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

/// phys_footprint via task_info(TASK_VM_INFO): the metric Activity
/// Monitor reports, excluding shared framework pages that inflate
/// ru_maxrss. Comparable to the Windows private-bytes figure.
/// Returns 0.0 if the call fails (caller falls back to ru_maxrss).
fn phys_footprint_mb() -> f64 {
    // TASK_VM_INFO = 22. In task_vm_info_data_t, phys_footprint is the
    // 19th u64-sized field (byte offset 144).
    const TASK_VM_INFO: u32 = 22;
    const PHYS_FOOTPRINT_U64_INDEX: usize = 18;
    extern "C" {
        fn mach_task_self() -> u32;
        fn task_info(task: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
    }
    unsafe {
        let mut buf = [0u64; 64];
        let mut count = (buf.len() * 2) as u32; // count is in 32-bit words
        let rc = task_info(
            mach_task_self(),
            TASK_VM_INFO,
            buf.as_mut_ptr() as *mut i32,
            &mut count,
        );
        if rc == 0 {
            buf[PHYS_FOOTPRINT_U64_INDEX] as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

pub fn run() -> i32 {
    let mut result = common::Result {
        platform: "macos",
        method: "cgevent",
        memory_kind: "phys_footprint_task_vm_info",
        ..Default::default()
    };

    let mtm = MainThreadMarker::new().expect("probe must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();

    let screen = NSScreen::mainScreen(mtm).expect("no main screen");
    let screen_frame = screen.frame();
    let screen_h = screen_frame.size.height;
    result.notes.push(format!(
        "main screen {}x{} @{}x (CI display may be virtual)",
        screen_frame.size.width,
        screen_frame.size.height,
        screen.backingScaleFactor()
    ));

    let target = make_window(mtm, common::TARGET, screen_h, &NSColor::whiteColor(), false);
    target.makeKeyAndOrderFront(None);

    // Four border windows + toolbar window; nothing covers the hole.
    let (fx, fy, fw, fh) = common::FRAME;
    let (hx, hy, hw, hh) = common::hole();
    let pieces = [
        (fx, fy, common::BORDER, fh),                       // left border
        (fx + fw - common::BORDER, fy, common::BORDER, fh), // right border
        (hx, hy + hh, hw, common::BORDER),                  // bottom border
        (hx, fy + common::TOOLBAR_H, hw, common::BORDER),   // top border
        (fx, fy, fw, common::TOOLBAR_H),                    // toolbar
    ];
    let frame_windows: Vec<_> = pieces
        .iter()
        .map(|&rect| make_window(mtm, rect, screen_h, &NSColor::redColor(), true))
        .collect();
    pump(&app, 300);

    let target_number = target.windowNumber();
    let frame_numbers: HashSet<isize> =
        frame_windows.iter().map(|w| w.windowNumber()).collect();

    // Count clicks by the window each event is delivered to.
    let counts = Rc::new(RefCell::new((0u32, 0u32))); // (target, frame)
    let counts_in_block = counts.clone();
    let frame_numbers_in_block = frame_numbers.clone();
    let mtm_in_block = mtm;
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        let event_ref = unsafe { event.as_ref() };
        if let Some(window) = event_ref.window(mtm_in_block) {
            let number = window.windowNumber();
            let mut c = counts_in_block.borrow_mut();
            if number == target_number {
                c.0 += 1;
            } else if frame_numbers_in_block.contains(&number) {
                c.1 += 1;
            }
        }
        event.as_ptr()
    });
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseDown, &block)
    };

    // Window-at-point diagnostics (NSPoint is bottom-left origin).
    let window_at = |x: i32, y: i32| {
        NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
            NSPoint::new(x as f64, screen_h - y as f64),
            0,
            mtm,
        )
    };
    let interior_center = (hx + hw / 2, hy + hh / 2);
    result.hit_test_interior_is_target =
        window_at(interior_center.0, interior_center.1) == target_number;
    let bp = common::border_point();
    result.hit_test_border_is_frame = frame_numbers.contains(&window_at(bp.0, bp.1));
    let tp = common::toolbar_point();
    result.hit_test_toolbar_is_frame = frame_numbers.contains(&window_at(tp.0, tp.1));

    // 100 interior clicks: 50 normal, 50 fast-entry.
    for (i, (x, y)) in common::interior_points().into_iter().enumerate() {
        click(&app, x, y, i >= 50);
        result.interior_clicks_sent += 1;
    }
    pump(&app, 200);
    result.interior_clicks_received_by_target = counts.borrow().0;

    // Border + toolbar clicks must land on a frame window.
    let frame_before = counts.borrow().1;
    for _ in 0..10 {
        click(&app, bp.0, bp.1, false);
        result.border_clicks_sent += 1;
    }
    pump(&app, 100);
    result.border_clicks_received_by_frame = counts.borrow().1 - frame_before;

    let frame_before = counts.borrow().1;
    for _ in 0..10 {
        click(&app, tp.0, tp.1, false);
        result.toolbar_clicks_sent += 1;
    }
    pump(&app, 100);
    result.toolbar_clicks_received_by_frame = counts.borrow().1 - frame_before;

    if counts.borrow().0 + counts.borrow().1 == 0 {
        // No synthesized event was delivered at all: CGEvent posting is
        // almost certainly permission-blocked in this environment. Fall
        // back to hit-test evidence and label it as such.
        result.method = "hit_test_fallback";
        result.notes.push(
            "no CGEvent clicks delivered (Accessibility/event-posting permission?); \
             result is window-at-point hit testing only, not click delivery"
                .into(),
        );
    }
    let footprint = phys_footprint_mb();
    if footprint > 0.0 {
        result.memory_mb = footprint;
        result.notes.push(format!(
            "ru_maxrss peak was {:.2} MB (includes shared framework pages; \
             budget judged on phys_footprint)",
            peak_rss_mb()
        ));
    } else {
        result.memory_kind = "peak_rss_ru_maxrss_fallback";
        result.memory_mb = peak_rss_mb();
        result
            .notes
            .push("task_info(TASK_VM_INFO) failed; fell back to ru_maxrss".into());
    }
    result.notes.push(
        "four-window sync on drag/resize and Retina/DPI behaviour are not proven by CI".into(),
    );

    if let Some(monitor) = monitor {
        unsafe { NSEvent::removeMonitor(&monitor) };
    }
    common::emit(&result)
}
