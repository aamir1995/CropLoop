# Changelog

All notable changes to CropLoop are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0-beta.6] - Unreleased

Beta.5 hardware-test fixes: encoding toolbar-only, honest
Make smaller, usable Small. See docs/UI_BETA6.md.

### Changed
- Encoding progress and Cancel live on the toolbar strip only;
  no panel opens while encoding. The result card is compact
  and appears when the GIF is ready.
- Make smaller offers two labelled choices (a bit smaller at
  the same dimensions, or half the dimensions) with estimated
  size ranges, and writes a new copy — the original is always
  kept, and neither choice goes below readable quality.
- Small is full-resolution gentle compression (less smooth),
  replacing half-resolution Small.
- While-recording size estimate is a range, not a single figure.

## [0.2.0-beta.5] - 2027-01-02

Encoder rebalance, click highlights and post-process overhaul.

### Added
- Click highlights: ring at click point in the GIF, gear toggle, on by default.
- Plain-language result card: size first, Copy GIF primary, Make smaller choices with estimated sizes.
- Encoding progress inside the expanded toolbar; no separate window.

### Changed
- Encoder thresholds rebalanced toward beta.3 file sizes at near-beta.4 quality; Small palette doubled for usable quality.
- Recording size estimate predicts finished GIF size per quality instead of raw spool bytes.

## [0.2.0-beta.4] - 2027-01-01

Expanded toolbar and beta.3 hardware-test fixes. See
[docs/UI_BETA4.md](docs/UI_BETA4.md).

### Added
- Result and gear expand in place from the floating toolbar
  (borderless panel, same width, grows upward/downward, Esc
  collapses); encoding progress and Cancel in the panel.
- 24 and 30 fps options with large-file warnings (default 10).

### Fixed
- Delayed start could stick at "Recording in 3...": countdown is
  now deadline-driven and survives stale state pushes.
- Bluish focus outline around the toolbar removed; neutral edge.
- Ghosting/shading: Sharp redraws every changed pixel;
  Balanced/Small change thresholds lowered.

## [0.2.0-beta.3] - 2027-01-01

Shell redesign. Windows only, as beta.2. The session state
machine, capture backends, spool, settings format and encoder are
carried over unchanged — the beta.2 encoder is used as-is, so file
sizes for the same content are unchanged. See
[docs/UI_BETA3.md](docs/UI_BETA3.md).

### Added

- Capture modes on the toolbar: **Region** (drag-select dotted
  rectangle), **Window** (hover highlights a window, click snaps
  the rectangle to it, still adjustable; recording follows the
  region, so the rectangle stays put if the window moves), and
  **Full screen** (whole monitor, with a large-file warning in the
  toolbar before Record).
- Delayed start: Off / 3 s / 5 s selector, with the countdown shown
  on the rectangle and the toolbar; Esc cancels.
- Live elapsed-seconds tag on the rectangle corner while recording
  (red border, `● 00:07`), updating every second alongside the
  toolbar clock and an approximate size estimate; paused shows the
  frozen time in amber. Paused time is excluded, matching the GIF
  duration.
- Drag-to-select startup on a dimmed desktop with a live size
  readout, restored previous region instead of a forced fresh drag,
  and a one-time first-run prompt above the toolbar with a
  don't-show-again option.

### Changed

- The capture shell is now a resizable dotted selection rectangle
  (dual-contrast border, corner and edge handles, click-through
  interior) plus one small floating toolbar holding mode, preset,
  Record, frame rate, quality, cursor, delay and the gear. The
  toolbar morphs in place for recording, paused and encoding
  states, and preset/quality warnings (large file, degraded
  quality) are subtitles in the menus themselves. The toolbar
  can be dragged across monitors, clamped fully inside the
  work area of whichever monitor its centre is over (on a
  monitor narrower than the toolbar, its controls shrink to
  fit so Mode and every other control stay reachable, and
  the M key cycles the capture mode), and its
  single last position is remembered (not one per monitor);
  the rectangle, by contrast, stays clamped to its own
  monitor.
- The result is a small card (preview, facts line, Copy / Open
  folder / Smaller / Record again / Delete / Done) and rare
  settings, help, diagnostics and recovery live in a compact
  gear sheet. Both are views in one lazy webview window,
  destroyed on close (except that closing while encoding keeps
  the result card, where progress and Cancel live). Done and
  Record again keep the saved GIF and discard the temporary
  recording; Delete removes the GIF; merely closing the card
  keeps the take. Closing the shell while the card is open
  leaves CropLoop running behind it — Done or closing the card
  then quits, Record again/Delete bring the shell back.
  Errors are a small toast above the toolbar, never modal, except the save
  dialogue when ask-before-saving is enabled.
- Settings carry over unchanged from beta.2; no action is needed on
  upgrade. Data-integrity behaviour is preserved: an unsaved
  spool-only take blocks a new recording in the same session
  until Retry, Done, Record again or Discard resolves it
  (merely closing the card does not; after a full restart it
  is a recovery offer and does not block recording), save
  dialogues lock the toolbar without deleting the take, and
  recovery offers keep their busy-state handling.
- Encoder explicitly unchanged in this release; file-size work is
  paused for the shell redesign.

### Removed

- The main window and its bottom control bar, along with the
  settings and help panels during capture. There is no window to
  manage while recording: rectangle plus toolbar is the whole
  product during capture.

## [0.2.0-beta.2] - 2026-12-31

Redesign round from first tester feedback. Windows only, as beta.1.

### Changed

- Media-player-style main window: a bottom control bar holds
  Record/Pause/Stop/Cancel, elapsed-time indicator, frame rate,
  quality, resolution preset dropdown, cursor and save options,
  with Settings/Help/Diagnostics one click away. The welcome
  message is now a simple prompt with a don't-show-again option,
  no settings in it. See [docs/UI_REDESIGN.md](docs/UI_REDESIGN.md).
- Resolution presets are a dropdown (640×360 to 1920×1080 plus
  custom) with contextual warnings: large-file risk for big
  regions at high frame rates, and a degraded-quality warning
  when Small downscales the output.
- Encoder, second size pass: content-adaptive settings for
  busy/video-like clips (perceptual change threshold, smaller
  palette with refined colours, lower frame-rate caps) and a
  genuinely small Small preset (half size, 1080p → 540p).
  Benchmarks: motion-heavy 1080p roughly halved again at
  Balanced, Small down ~60%, UI text quality held. See
  [docs/ENCODER.md](docs/ENCODER.md).

### Added

- Elapsed seconds indicator while recording (paused time
  excluded) and duration on the result view.
- In-window keyboard shortcuts for transport controls.

## [0.2.0-beta.1] - 2026-12-30

First public beta. Windows only; macOS, Linux and agent mode
(CLI/MCP/headless) are planned for later stages — see
[docs/PLAN.md](docs/PLAN.md) and the tester guide in
[docs/BETA.md](docs/BETA.md), which also lists the known limitations
of this beta.

### Fixed

- After saving, a second window could show only "loading…" and
  Record again: cancelled/failed encode states were one-shot events
  that a freshly created window could miss, and window
  create/destroy raced. Encode state now lives in a single UI
  snapshot the window renders from on load and on every change, and
  window operations are serialised. See
  [docs/UI_CONSOLIDATION.md](docs/UI_CONSOLIDATION.md).

### Changed

- One main window for everything: welcome (first run, with
  "Don't show this again"), recording result, settings, help,
  diagnostics and recovery are views in a single lazy window instead
  of separate settings/result windows. Closing the window keeps the
  take available on reopen; Done / Record again / Delete discard it.
- Encoder size optimisation after real-hardware testing (1080p at
  20 fps produced ~26 MB for a few seconds): lossy colour
  quantisation, change-threshold dirty detection, adaptive palette,
  and per-preset frame-rate caps (Small 10, Balanced 15) cut
  motion-heavy 1080p clips by roughly 45% at Balanced and ~70% at
  Small in benchmarks, with UI text quality held. See
  [docs/ENCODER.md](docs/ENCODER.md).
- Settings gained preset descriptions and a size-expectation hint
  (large regions at 15–20 fps, especially Sharp, produce very large
  GIFs). No loading dead-ends: every state shows content or an
  error with a retry.

### Added

- Native, always-on-top capture frame with a click-through interior:
  drag/resize, size presets (800×450, 1280×720, 640×360), numeric
  width × height entry, and distinct idle/recording/paused states.
  The frame can move while recording; resizing is locked until stop.
- Screen capture via Windows Graphics Capture on Windows 10 version
  2004+ / Windows 11 (primary monitor in this beta), with cursor
  shown/hidden and CropLoop's own windows excluded from the capture.
- Record / pause / resume / stop / cancel-discard, with
  Ctrl+Alt+Shift+P (pause/resume) and Ctrl+Alt+Shift+S (stop)
  hotkeys registered only while recording and configurable in
  Settings.
- Frame rates of 5/10/12/15/20 fps (default 10) and Small /
  Balanced / Sharp quality presets, encoded by CropLoop's automatic
  dirty-rect encoder optimised for UI content — small, sharp GIFs
  without content classification.
- Record-to-spool then encode after Stop, with encode progress and
  cancel, a max-duration safety stop (2 minutes by default),
  spool-cap stop-and-save, and crash recovery: unfinished recordings
  are offered for recovery or discard on next launch.
- Auto-save to a configurable folder (default `Pictures/CropLoop/`)
  with timestamped file names.
- Result window with preview, size/dimensions/duration and
  dropped-frame count, size warnings, Re-export smaller without
  re-recording, Delete, Open folder, Copy file, Copy path and
  Record again.
- Settings persistence (frame rate, quality, cursor, save folder,
  hotkeys). Local-only throughout: no telemetry, no account, no
  network use.
- Unsigned Windows installer and `SHA256SUMS` published via GitHub
  Releases; see [docs/BETA.md](docs/BETA.md) for checksum
  verification and the SmartScreen walkthrough.
- First-run welcome/help in Settings (reopenable), Copy diagnostics
  for bug reports, and ask-before-saving with a native save dialog.

### Known limitations

See [docs/BETA.md](docs/BETA.md#known-limitations) for the full,
honest list. In short: Windows only, unsigned installer,
primary-monitor capture only, GIF only, no click highlights yet,
a yellow capture border may remain visible while recording, and real-hardware behaviours (multi-monitor
/DPI, HDR, protected content, recording CPU/RAM, hotkey conflicts,
clipboard paste targets) are not yet verified beyond CI.

## 0.1.0

Not a public release. 0.1.0 was an unpublished placeholder version
used to prove the draft-release pipeline end to end before real
features depended on it; no installer was published for it.
