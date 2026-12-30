//! CropLoop Spike 1 — native frame click-through probe (throwaway).
//!
//! Windows: one frame window shaped by SetWindowRgn (border + toolbar,
//! hollow interior) over a click-counting target window; 100 synthesized
//! interior clicks must all reach the target.
//! macOS: four border windows + toolbar window over a target window; same
//! click test via CGEvent, with a window-at-point hit-test fallback if
//! event posting is permission-blocked (as it may be in CI).

mod common;

#[cfg(windows)]
mod windows_probe;
#[cfg(target_os = "macos")]
mod macos_probe;

fn main() {
    #[cfg(windows)]
    let code = windows_probe::run();
    #[cfg(target_os = "macos")]
    let code = macos_probe::run();
    #[cfg(not(any(windows, target_os = "macos")))]
    let code = {
        let result = common::Result {
            platform: "unsupported",
            method: "none",
            notes: vec![
                "Spike 1 probes Windows and macOS only; run via CI (ci/spike1.yml)".into(),
            ],
            ..Default::default()
        };
        // Still emit JSON so local runs verify the report shape; exit 2 =
        // "not run here", distinct from a real pass (0) or fail (1).
        let _ = common::emit(&result);
        2
    };
    std::process::exit(code);
}
