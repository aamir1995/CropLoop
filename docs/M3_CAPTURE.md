# M3 — Windows Graphics Capture backend

Milestone M3 of [WINDOWS_BETA_PLAN.md](WINDOWS_BETA_PLAN.md), built
on the Spike 3 probe (WGC frames in CI, 312 µs avg moving CPU
crop, cursor/border toggles, own-window exclusion affinity 17).
Record flow and result window are M4; this milestone is the
backend plus a CI self-test.

## Design

`crates/croploop-capture` — engine crate, no Tauri dependency.

- `CaptureBackend` trait: `start(config)` / `stop()` /
  `set_crop(region)` / `set_cursor_enabled(bool)` /
  `next_frame(timeout) -> Option<Frame>` (`None` = static-screen
  tick, plan §7) / `stats()` / `stop_reason()` / `source_info()`
  / `border_status()`. Crop coordinates are source-relative
  physical pixels; M4 converts frame screen coordinates using the
  backend's monitor rect.
- `WgcBackend` (Windows, `windows` 0.58 target-gated): primary
  monitor capture item via `IGraphicsCaptureItemInterop`, D3D11
  device, free-threaded frame pool (2 buffers, BGRA8), polling
  `TryGetNextFrame` inside `next_frame`'s timeout.
- Dynamic crop: per frame, `CopySubresourceRegion` copies only
  the crop box GPU-side into a staging texture (recreated when
  the crop size changes), then a measured CPU row copy out of the
  mapped staging texture. `CaptureStats::crop_avg_us` reports the
  copy+map+row-copy average. Spike 3's full-frame staging +
  CPU crop measured 312 µs; the CI self-test budget is a generous
  <5 ms avg including GPU readback on a shared runner. The real
  budget is recording CPU ≤50% of one core at 800×450@10 fps
  (plan §4) — to be measured on real hardware in M5.
- Timestamps: frame `SystemRelativeTime` (QPC-based, 100 ns)
  relative to a QPC origin at `start`, clamped non-decreasing
  (`PtsTracker`, unit-tested). Paused-time exclusion is M4's.
- `SyntheticBackend`: generated gradient/block/cursor frames with
  virtual deterministic pts, frame limit, all-black mode. Drives
  unit tests and the M4 synthetic → spool → GIF smoke test.

## Toggles and consent

- Cursor: `IsCursorCaptureEnabled` set before first frame and
  live via `set_cursor_enabled` (Windows 10 2004+, the plan
  floor). Self-test verifies both directions are accepted.
- Border: `BorderPreference::RemoveIfConsented` (default) calls
  `GraphicsCaptureAccess::RequestAccessAsync(Borderless)`, polled
  with a 2 s cap so a prompt can never hang recording, then
  `SetIsBorderRequired(false)` only on `Allowed`. Every other
  outcome is a `BorderStatus` (`ConsentDenied`,
  `NotDeclaredByApp`, `DeniedBySystem`, `Unavailable`,
  `Unsupported` pre-build-20348) and recording continues with the
  border. **Unpackaged feasibility:** border removal needs the
  `graphicsCaptureWithoutBorder` package capability, so the
  current unpackaged NSIS build is expected to land on
  `NotDeclaredByApp` and keep the yellow border; MSIX/sparse
  identity is the known route if beta feedback demands removal.
  The self-test reports the actual status from CI.
- Own-window exclusion: `exclude_window_from_capture(hwnd)`
  helper (`WDA_EXCLUDEFROMCAPTURE`, affinity read back = 17);
  `verify_own_window_exclusion()` diagnostic used by the
  self-test. M4 applies it to frame/result windows.

## HDR, protected content, disconnect

- HDR: DXGI output matching the captured monitor is inspected
  (`IDXGIOutput6::GetDesc1`); PQ (G2084) or HLG colour space sets
  `SourceInfo::hdr` and `FrameFlags::hdr_source`. Frames are
  still BGRA8 — the OS tone-maps into the requested format; we
  flag rather than convert, so the UI can warn. Colour accuracy
  on real HDR displays is unproven.
- Protected content: `FrameFlags::all_black` when every pixel is
  black (DRM video, or a genuinely black screen — indistinguishable
  by design). M4/result screen can warn instead of silently
  saving a black GIF.
- Disconnect/resize/scale change: capture item `Closed` event
  and any `ContentSize` change set `StopReason::SourceClosed` /
  `DisplayChanged`; `next_frame` returns `SourceLost` and the
  record flow stops cleanly and saves the take (plan §6). The
  pool is deliberately not recreated mid-take: after a display
  change the region mapping is untrustworthy.

## DXGI fallback

Deferred, per plan ("only if WGC proves insufficient"). WGC is
supported on the whole supported floor (Windows 10 2004+), Spike 3
proved delivery in CI, and DXGI Desktop Duplication would add a
second backend to maintain for pre-2004 systems we do not support.
Revisit only if beta reports show WGC failing on supported builds.

## CI self-test

`examples/capture_selftest.rs` in the windows-app job: ~3 s
primary-monitor capture, crop sliding every frame (frame moving
mid-recording), asserts frames > 0, monotonic pts, crop avg
<5 ms, cursor toggle both ways, exclusion affinity 17; reports
border status, source size/HDR/colour space, black/dropped
counts as JSON. Exit 0/1/2 (unsupported off-Windows).

## Unproven

- Real HDR display behaviour and tone-mapping quality.
- Border-removal consent UX on a packaged build; unpackaged is
  expected to keep the border (status reported, not hidden).
- Multi-monitor capture (primary only in M3), display disconnect
  and DPI/scale change on real hardware — code paths exist, CI
  cannot exercise them.
- Recording CPU on a mid-range laptop at 800×450@10 fps.
- Screen-edge regions where the capture border may enter the crop.
- Static-screen frame delivery cadence on real desktops (WGC may
  deliver nothing for long stretches; `next_frame` timeout ticks
  cover the clock).
