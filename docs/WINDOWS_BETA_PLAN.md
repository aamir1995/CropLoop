# Windows beta plan

Stage 1 of the staged delivery in [PLAN.md](PLAN.md):
Windows beta → macOS beta → Wayland beta → X11 → 1.0.
Spike evidence: [SPIKE_RESULTS.md](SPIKE_RESULTS.md).
Decisions (2026-12-30): dirty-rect/UI encoder approved as the
sole automatic encoder; full Spike 5 skipped, release pipeline
folded in here as milestone 0.

Constraints carried from the plan: GIF-only, AGPL-3.0-or-later,
Rust core + native frame, Tauri 2 only for lazy settings/preview/
result windows, record-to-spool then encode after Stop, budgets in
PLAN.md §4, Windows floor 10 version 2004. No test hardware:
verification is CI (windows-latest) plus beta testers for the
real-display list at the end. No paid signing yet; unsigned beta
with SmartScreen documentation, Certum/SignPath decision deferred
until there are users.

Each milestone ends at a review gate. Nothing in a later
milestone starts without the previous gate passing.

## M0 — Product scaffold + release pipeline (slim Spike 5)

- Cargo workspace: `crates/croploop-core`, `crates/croploop-capture`,
  `crates/croploop-encode`, `crates/croploop-spool`, app crate;
  engine crates have no Tauri dependency.
- CI per push/PR: fmt, clippy, tests, Windows build.
- Tag `v*` → GitHub Actions → **draft** release with Windows NSIS
  installer + SHA256SUMS; human publishes. Proven end-to-end on a
  minimal app shell before real features depend on it.
- Full AGPL licence text in repo (currently a notice + link).

Acceptance: a tagged draft release with an installable (unsigned)
NSIS package produced entirely by CI; installer ≤20 MB budget check
wired into CI.

## M1 — Engine: timing, spool, encoder (Rust port of Spike 4)

- Port the Spike 4 Python prototype to Rust: dirty-rect/UI encoder
  (shared palette, no dithering, sub-rect diffs, identical-frame
  coalescing), spool (changed-rect chunks, QOI + compression,
  keyframe every 100 frames, length+CRC framing, crash recovery to
  last complete chunk), timing (actual-timestamp centisecond
  quantization, min delay 2 cs, hold-newest frame-rate limiter).
- Spool in app cache folder, 500 MB cap, stop-and-save at cap,
  recover/discard offer on next launch after crash/quit.
- Encoder behind an interface; gifski not shipped.

Acceptance: Spike 4 benchmark reproduced from Rust in CI at or
better than prototype sizes/times; timing test suite ported and
passing; spool crash-recovery test passing.

## M2 — Native frame (Windows)

- `SetWindowRgn` frame from Spike 1: click-through interior,
  interactive border + native toolbar, drag/resize, size readout,
  numeric size entry, presets, dual-contrast border,
  idle/recording/paused states.
- Resize locked while recording, UI explains why. Frame movable
  while recording.
- Per-monitor DPI awareness; region clamped to one monitor.

Acceptance: Spike 1 click test passes against the product frame in
CI (100/100 interior, border/toolbar), idle RAM ≤60 MB with frame
shown and no webview, cold start to frame ≤1 s.

## M3 — Capture backend (Windows Graphics Capture)

- WGC source stream + dynamic crop (frame moves mid-recording),
  crop near GPU where practical, CPU copy measured against the
  recording-CPU budget (≤50% one core at 800×450@10fps).
- Cursor shown/hidden toggle, own-window exclusion, capture-border
  handling incl. consent flow for border removal and the unpackaged
  fallback (accept border where removal is unavailable).
- HDR and protected-content (black frame) detection; display
  disconnect / scale change mid-recording stops cleanly and saves
  the take. DXGI fallback only if WGC proves insufficient.

Acceptance: CI capture test delivers frames and crops within
budget; border/cursor/affinity toggles verified as in Spike 3.

## M4 — Record flow + result window

- Record / pause / resume / stop / cancel-discard; hotkeys
  Ctrl+Alt+Shift+P (pause/resume) and Ctrl+Alt+Shift+S (stop),
  registered only while recording, configurable, conflict-checked.
- FPS presets 5/10/12/15/20 (default 10), quality presets
  Small/Balanced/Sharp, max-duration safety stop (default 2 min).
- Auto-save to configurable folder (default `Pictures/CropLoop/`),
  timestamped; optional ask-first.
- Result window (lazy Tauri webview, destroyed on close): preview,
  size, dimensions/duration, dropped-frame count, size warnings,
  Re-export smaller from spool, Delete, Open folder, Copy file
  (file-URI clipboard), Copy path, Record again. Encode progress +
  cancel; cancel keeps the spool.
- Launcher relaunch during recording restores a Stop window.
  Settings persistence. No telemetry, no network.

Acceptance: end-to-end CI smoke test (synthetic capture source →
spool → GIF) plus budget checks; result-window RAM ≤150 MB.

## M5 — Beta hardening + release

- Permission/onboarding copy, error diagnostics, README install
  instructions incl. SmartScreen walkthrough for the unsigned beta.
- Budget audit against PLAN.md §4 in CI; fix or explicitly revise
  budgets with evidence.
- First public beta: draft release published manually, changelog,
  feedback channel (GitHub issues), beta-tester call for the
  real-hardware checklist below.

Acceptance: published beta release; known-limitations list in
release notes.

## Real-hardware checklist (beta testers)

CI cannot prove these; they gate 1.0, not the Windows beta:

- Multi-monitor and per-monitor DPI changes, drag/resize tearing.
- HDR displays, protected-content black frames.
- Capture-border removal consent UX unpackaged; screen-edge regions.
- Recording CPU on mid-range laptops; size comparison against established tools on
  real UI clips (the one Spike 4 gate still open).

## Out of scope for Windows beta

macOS/Linux builds, GIF editor, MP4/WebM, audio, webcam, cloud
sharing, auto-update, paid code signing, package managers
(winget etc. after 1.0).
