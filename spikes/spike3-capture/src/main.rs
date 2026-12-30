//! CropLoop Spike 3 — native capture probe (throwaway).
//!
//! Windows: Windows Graphics Capture of the primary monitor for ~3 s,
//! frame/timestamp/crop-cost findings, cursor + border properties,
//! own-window exclusion via display affinity.
//! macOS: ScreenCaptureKit permission state, shareable content, and a
//! short stream capture if permission allows.
//! Findings are data: blocked capture in CI is a finding, not a crash.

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
        let mut report = common::Report::new("unsupported", "none");
        report.verdict = "unsupported";
        report.note("Spike 3 probes Windows and macOS only; run via CI (ci/spike3.yml)");
        common::emit(&report)
    };
    std::process::exit(code);
}
