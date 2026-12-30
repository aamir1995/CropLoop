//! macOS: ScreenCaptureKit permission + shareable content + stream.
//!
//! Findings are data: permission denial in CI is the expected outcome
//! and is reported as "blocked_by_environment", with the exact error.
//! Every wait has a hard timeout; the probe never hangs and never
//! triggers a permission prompt it cannot answer (preflight only,
//! no CGRequestScreenCaptureAccess).

use crate::common;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};
use std::ffi::c_void;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CVPixelBufferLockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetWidth(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetBytesPerRow(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetBaseAddress(buf: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetPixelFormatType(buf: *mut c_void) -> u32;
}

const CONTENT_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_SECS: u64 = 3;

#[derive(Default)]
struct Stats {
    frames: u32,
    width: usize,
    height: usize,
    pixel_format: u32,
    pts_seconds: Vec<f64>,
    crop_micros_total: u128,
    crop_count: u32,
    last_checksum: u64,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CropLoopSpike3Output"]
    #[ivars = Arc<Mutex<Stats>>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            _type: SCStreamOutputType,
        ) {
            // Never panic across the ObjC callback boundary (abort).
            let stats = self.ivars().clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                unsafe { Self::handle_frame(&stats, sample_buffer) }
            }));
        }
    }
);

impl Output {
    unsafe fn handle_frame(stats: &Arc<Mutex<Stats>>, sample_buffer: &CMSampleBuffer) {
            let pts = sample_buffer.presentation_time_stamp();
            let Some(image) = sample_buffer.image_buffer() else {
                return;
            };
            let buf = &*image as *const _ as *mut c_void;
            // kCVPixelBufferLock_ReadOnly = 1
            if CVPixelBufferLockBaseAddress(buf, 1) != 0 {
                return;
            }
            let (w, h, stride, base, fmt) = (
                CVPixelBufferGetWidth(buf),
                CVPixelBufferGetHeight(buf),
                CVPixelBufferGetBytesPerRow(buf),
                CVPixelBufferGetBaseAddress(buf),
                CVPixelBufferGetPixelFormatType(buf),
            );
            let mut crop = (0u128, 0u64);
            // Packed BGRA only: stride must cover w*4 or the slice/crop
            // arithmetic below would read out of bounds.
            if !base.is_null() && w > 0 && h > 0 && stride >= w * 4 {
                if let Some(len) = stride.checked_mul(h) {
                    let bytes = std::slice::from_raw_parts(base as *const u8, len);
                    let frame_no = stats
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .frames;
                    let (x, y) =
                        common::moving_origin(frame_no, w as u32, h as u32, 800, 450);
                    crop =
                        common::crop_timed(bytes, w as u32, h as u32, stride, x, y, 800, 450);
                }
            }
            CVPixelBufferUnlockBaseAddress(buf, 1);

            let mut guard = stats.lock().unwrap_or_else(|e| e.into_inner());
            guard.frames += 1;
            guard.width = w;
            guard.height = h;
            guard.pixel_format = fmt;
            if pts.timescale != 0 {
                guard.pts_seconds.push(pts.value as f64 / pts.timescale as f64);
            }
            if crop.0 > 0 {
                guard.crop_micros_total += crop.0;
                guard.crop_count += 1;
                guard.last_checksum = crop.1;
            }
    }

    fn new(stats: Arc<Mutex<Stats>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(stats);
        unsafe { msg_send![super(this), init] }
    }
}

pub fn run() -> i32 {
    let mut report = common::Report::new("macos", "screencapturekit");
    // Main-thread autorelease pool: SCK/Foundation hand back
    // autoreleased objects; without a pool their lifetimes are
    // undefined-ish (leak at best). Completion handlers retain what
    // they send us before their own pool can drain (see probe()).
    let result = objc2::rc::autoreleasepool(|_| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(&mut report)))
    });
    match result {
        Ok(()) => {}
        Err(_) => {
            report.error("probe panicked (see stderr); treating as probe failure");
            report.verdict = "failed";
        }
    }
    common::emit(&report)
}

fn error_string(error: &NSError) -> String {
    format!(
        "{} code {}: {}",
        error.domain(),
        error.code(),
        error.localizedDescription()
    )
}

fn probe(report: &mut common::Report) {
    common::checkpoint(report, "preflight");
    let preflight = unsafe { CGPreflightScreenCaptureAccess() };
    report.finding_bool("screen_recording_permission_preflight", preflight);
    report.note(
        "preflight only; CGRequestScreenCaptureAccess not called (would prompt, \
         and a grant needs relaunch anyway - plan §6)",
    );
    if !preflight {
        // Expected CI outcome. Do NOT call getShareableContent: without
        // permission it can only error, and in a headless/no-TCC-grant
        // session it is also the prime segfault suspect (first CI run
        // died with no result JSON). Permission state is the finding.
        report.verdict = "blocked_by_environment";
        report.note(
            "no screen-recording permission; getShareableContent not \
             called (guarded by preflight). On a real machine the \
             onboarding flow grants permission and relaunches.",
        );
        common::checkpoint(report, "blocked_no_permission");
        return;
    }

    // --- Shareable content (10 s hard timeout) -------------------------
    // Handler params are +0 (autoreleased on SCK's queue). Retain
    // INSIDE the handler, before that queue's pool can drain, and send
    // ownership (+1) across the channel. Sending the raw pointer and
    // retaining later on the main thread races the pool drain and can
    // retain a deallocated object — likely the first run's segfault.
    // SCShareableContent is not Send, so ownership crosses as a raw
    // pointer that is already +1; the receiver reclaims it with
    // Retained::from_raw. If the receiver has timed out, the handler
    // drops the Retained itself instead of leaking/dangling.
    let (tx, rx) = mpsc::channel::<(usize, Option<Retained<NSError>>)>();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let content_owned = unsafe { Retained::retain(content) }
                .map(|r| Retained::into_raw(r) as usize)
                .unwrap_or(0);
            let error_owned = unsafe { Retained::retain(error) };
            if tx.send((content_owned, error_owned)).is_err() && content_owned != 0 {
                // Receiver gone (timeout): reclaim the +1 we created.
                drop(unsafe {
                    Retained::from_raw(content_owned as *mut SCShareableContent)
                });
            }
        },
    );
    common::checkpoint(report, "get_shareable_content");
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    let (content_ptr, error) = match rx.recv_timeout(CONTENT_TIMEOUT) {
        Ok(pair) => pair,
        Err(_) => {
            // SCK may still call the handler later; leaking the block
            // keeps the captured sender valid for that late call.
            std::mem::forget(block);
            report.error("getShareableContent completion handler not called within 10 s");
            report.verdict = "blocked_by_environment";
            return;
        }
    };
    if let Some(error) = error {
        if content_ptr != 0 {
            drop(unsafe { Retained::from_raw(content_ptr as *mut SCShareableContent) });
        }
        report.error(format!("getShareableContent: {}", error_string(&error)));
        report.verdict = "blocked_by_environment";
        report.note("permission denial in CI is expected; onboarding flow is a beta concern");
        return;
    }
    if content_ptr == 0 {
        report.error("getShareableContent returned neither content nor error");
        report.verdict = "blocked_by_environment";
        return;
    }
    // SAFETY: pointer is the +1 retain created in the handler above.
    let content = unsafe { Retained::from_raw(content_ptr as *mut SCShareableContent) }
        .expect("non-null SCShareableContent");
    common::checkpoint(report, "shareable_content_received");

    let displays = unsafe { content.displays() };
    let windows = unsafe { content.windows() };
    let applications = unsafe { content.applications() };
    report.finding_num("shareable_displays", displays.count());
    report.finding_num("shareable_windows", windows.count());
    report.finding_num("shareable_applications", applications.count());

    let Some(display) = displays.firstObject() else {
        report.error("shareable content contains no displays");
        report.verdict = "blocked_by_environment";
        return;
    };
    report_display(report, &display);

    // --- Short stream capture of the main display ----------------------
    // Own-window exclusion mechanism: SCContentFilter excludingWindows
    // (product passes its own windows; probe passes none, it has none).
    common::checkpoint(report, "content_filter");
    let excluded: Retained<NSArray<SCWindow>> = NSArray::new();
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &excluded,
        )
    };
    report.finding_bool("content_filter_excluding_windows_created", true);

    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(display.width() as usize);
        config.setHeight(display.height() as usize);
        config.setShowsCursor(true);
        // 'BGRA'
        config.setPixelFormat(0x4247_5241);
    }
    report.finding_bool("shows_cursor_settable", true);

    common::checkpoint(report, "stream_create");
    let stats = Arc::new(Mutex::new(Stats::default()));
    let output = Output::new(stats.clone());
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            None,
        )
    };
    let queue = dispatch2::DispatchQueue::new("io.github.croploop.spike3", None);
    let output_proto: &ProtocolObject<dyn SCStreamOutput> =
        ProtocolObject::from_ref(&*output);
    if let Err(e) = unsafe {
        stream.addStreamOutput_type_sampleHandlerQueue_error(
            output_proto,
            SCStreamOutputType::Screen,
            Some(&queue),
        )
    } {
        report.error(format!("addStreamOutput: {}", error_string(&e)));
        report.verdict = "blocked_by_environment";
        return;
    }

    // Same retain-inside-handler rule as getShareableContent.
    let (tx, rx) = mpsc::channel::<Option<Retained<NSError>>>();
    let start_block = RcBlock::new(move |error: *mut NSError| {
        let _ = tx.send(unsafe { Retained::retain(error) });
    });
    common::checkpoint(report, "stream_start");
    unsafe { stream.startCaptureWithCompletionHandler(Some(&start_block)) };
    match rx.recv_timeout(CONTENT_TIMEOUT) {
        Ok(None) => report.finding_bool("stream_start_ok", true),
        Ok(Some(error)) => {
            report.error(format!("startCapture: {}", error_string(&error)));
            report.verdict = "blocked_by_environment";
            return;
        }
        Err(_) => {
            std::mem::forget(start_block);
            report.error("startCapture completion not called within 10 s");
            report.verdict = "blocked_by_environment";
            return;
        }
    }
    common::checkpoint(report, "stream_running");

    std::thread::sleep(Duration::from_secs(STREAM_SECS));

    let (tx, rx) = mpsc::channel::<Option<Retained<NSError>>>();
    let stop_block = RcBlock::new(move |error: *mut NSError| {
        let _ = tx.send(unsafe { Retained::retain(error) });
    });
    common::checkpoint(report, "stream_stop");
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&stop_block)) };
    if rx.recv_timeout(Duration::from_secs(5)).is_err() {
        std::mem::forget(stop_block);
        report.note("stopCapture completion not called within 5 s");
    }
    common::checkpoint(report, "stream_stopped");

    let guard = stats.lock().unwrap_or_else(|e| e.into_inner());
    report.finding_num("frames_received", guard.frames);
    report.finding_str("frame_size", &format!("{}x{}", guard.width, guard.height));
    report.finding_str(
        "frame_pixel_format_fourcc",
        &fourcc(guard.pixel_format),
    );
    let monotonic = guard.pts_seconds.windows(2).all(|w| w[1] >= w[0]);
    report.finding_bool("frame_timestamps_monotonic", monotonic);
    if guard.crop_count > 0 {
        report.finding_num(
            "cpu_crop_800x450_avg_us",
            guard.crop_micros_total / guard.crop_count as u128,
        );
        report.finding_num("cpu_crop_count", guard.crop_count);
        report.finding_num("last_crop_checksum", guard.last_checksum);
    }
    if guard.frames > 0 && guard.crop_count > 0 {
        report.verdict = "proven";
    } else if guard.frames > 0 {
        report.verdict = "failed";
        report.note("frames arrived but none could be cropped");
    } else {
        report.verdict = "blocked_by_environment";
        report.note(
            "stream started but no frames in 3 s; static screen / headless \
             session may deliver none",
        );
    }
}

fn report_display(report: &mut common::Report, display: &SCDisplay) {
    unsafe {
        report.finding_num("display_id", display.displayID());
        report.finding_str(
            "display_size_points",
            &format!("{}x{}", display.width(), display.height()),
        );
        let frame = display.frame();
        report.finding_str(
            "display_frame",
            &format!(
                "{}x{} at ({},{})",
                frame.size.width, frame.size.height, frame.origin.x, frame.origin.y
            ),
        );
    }
    report.note(
        "SCDisplay size is in points; Retina pixel size depends on stream \
         configuration (logical default, Retina opt-in - plan §6)",
    );
}

fn fourcc(v: u32) -> String {
    let bytes = v.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic()) {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{v:08x}")
    }
}
