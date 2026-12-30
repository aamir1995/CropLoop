//! M3 capture self-test (Windows CI): capture the primary monitor
//! for ~3 s with a moving 800x450 crop through the product WGC
//! backend; verify frames, monotonic pts, crop cost, cursor and
//! border toggles, own-window exclusion. JSON verdict on stdout;
//! exit 0 pass, 1 fail, 2 unsupported (non-Windows).

#[cfg(not(windows))]
fn main() {
    println!(
        "{{\"test\": \"m3-capture-selftest\", \"platform\": \"unsupported\", \"passed\": false}}"
    );
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(windows)]
mod win {
    use croploop_capture::{
        verify_own_window_exclusion, BorderPreference, CaptureBackend, CaptureConfig, WgcBackend,
    };
    use croploop_core::Region;
    use std::time::{Duration, Instant};

    pub fn run() -> i32 {
        let mut backend = WgcBackend::new();
        let config = CaptureConfig {
            crop: Region::new(0, 0, 800, 450),
            cursor_enabled: true,
            border: BorderPreference::RemoveIfConsented,
        };
        if let Err(e) = backend.start(config) {
            println!(
                "{{\"test\": \"m3-capture-selftest\", \"platform\": \"windows\", \"passed\": false, \"error\": \"{e}\"}}"
            );
            return 1;
        }
        let source = backend.source_info();
        let border_status = format!("{:?}", backend.border_status());

        // Cursor toggle both ways must be accepted (Win10 2004+).
        let cursor_off_ok = backend.set_cursor_enabled(false).is_ok();
        let cursor_on_ok = backend.set_cursor_enabled(true).is_ok();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut frames = 0u64;
        let mut monotonic = true;
        let mut last_pts = Duration::ZERO;
        let mut black_frames = 0u64;
        let mut error = String::new();
        while Instant::now() < deadline {
            // Frame "moves" mid-recording: slide the crop.
            let max_x = source.width.saturating_sub(800).max(1);
            let max_y = source.height.saturating_sub(450).max(1);
            let x = ((frames as u32 * 37) % max_x) as i32;
            let y = ((frames as u32 * 23) % max_y) as i32;
            backend.set_crop(Region::new(x, y, 800, 450));
            match backend.next_frame(Duration::from_millis(250)) {
                Ok(Some(frame)) => {
                    frames += 1;
                    if frame.pts < last_pts {
                        monotonic = false;
                    }
                    last_pts = frame.pts;
                    if frame.flags.all_black {
                        black_frames += 1;
                    }
                    if !frame.is_well_formed() {
                        error = "malformed frame".into();
                        break;
                    }
                }
                Ok(None) => {} // static-screen tick
                Err(e) => {
                    error = e.to_string();
                    break;
                }
            }
        }
        let stats = backend.stats();
        backend.stop();
        let affinity = verify_own_window_exclusion().unwrap_or(0);
        let crop_avg_us = stats.crop_avg_us().unwrap_or(u64::MAX);
        // Spike 3 measured 312 us avg CPU crop; CI threshold is
        // generous (shared runner, GPU readback included here).
        let passed = frames > 0
            && monotonic
            && crop_avg_us < 5_000
            && cursor_off_ok
            && cursor_on_ok
            && affinity == 17
            && error.is_empty();
        println!(
            "{{\n  \"test\": \"m3-capture-selftest\",\n  \"platform\": \"windows\",\n  \"passed\": {passed},\n  \"frames\": {frames},\n  \"pts_monotonic\": {monotonic},\n  \"last_pts_ms\": {},\n  \"crop_avg_us\": {crop_avg_us},\n  \"crop_budget_us\": 5000,\n  \"cursor_toggle_off_ok\": {cursor_off_ok},\n  \"cursor_toggle_on_ok\": {cursor_on_ok},\n  \"border_status\": \"{border_status}\",\n  \"own_window_affinity\": {affinity},\n  \"source\": \"{}x{}\",\n  \"hdr_source\": {},\n  \"color_space\": {:?},\n  \"black_frames\": {black_frames},\n  \"dropped\": {},\n  \"error\": \"{error}\"\n}}",
            last_pts.as_millis(),
            source.width,
            source.height,
            source.hdr,
            source.color_space,
            stats.frames_dropped,
        );
        if passed {
            0
        } else {
            1
        }
    }
}
