# UI redesign — media-player control bar (post-beta.1 feedback)

> **Historical record (beta.2).** This shell was replaced in
> 0.2.0-beta.3 by the dotted selection rectangle and floating
> toolbar; see [UI_BETA3.md](UI_BETA3.md). Kept for the design
> history and the data-integrity reasoning it records.

Tester feedback after the first real-hardware test: the main window
should work like a media player — one recording window with a bottom
control bar holding every control and setting — the welcome should be
a simple prompt, recording needs a seconds indicator, and the
resolution preset should be a dropdown with warnings. This note
records the design; [UI_CONSOLIDATION.md](UI_CONSOLIDATION.md) remains
the record of the single-window snapshot architecture it builds on.

## Layout

- **Stage above, control bar below.** The single lazy main window is
  a full-height column: slim header, a scrolling stage (recording
  preview/result, settings, help, diagnostics, recovery views),
  contextual warnings, then a sticky bottom control bar. The result
  preview and its actions sit directly above the warnings/bar, so a
  finished take reads as "player screen + transport".
- **Control bar, row 1 (transport):** Record / Pause–Resume / Stop /
  Cancel, the elapsed clock (mm:ss, phase dot and label), and access
  to Recording / Settings / Help / Diagnostics / Recovery (with the
  recovery count badge). Buttons enable/disable by phase; keyboard
  shortcuts in the window are `R` record, `P` pause/resume, `S` stop,
  `Esc` cancel (ignored while typing in a field), with
  `aria-keyshortcuts`, labels and visible focus rings throughout.
- **Control bar, row 2 (quick settings):** frame rate, quality,
  resolution preset dropdown, cursor toggle, "ask before saving",
  save folder. Except for the resolution preset, these save
  immediately through the existing `save_settings` command and
  apply from the next recording. The resolution preset applies
  immediately, is not persisted, and a restart restores the
  default 800×450. They lock while recording/paused/encoding so
  the settings a take used are never ambiguous. The Settings view
  keeps hotkeys, the startup welcome toggle and quality/size
  guidance.
- **Welcome is a dialog only:** brief text, Get started, and a
  "Don't show this again" checkbox (ticked by default), as a modal
  `alertdialog` over the stage with the control bar unreachable
  behind it. No settings or help buttons in it; full text is in Help.
  Persistence is unchanged (`set_onboarding_seen`).

## Behaviour

- **Transport commands** (`record_start/pause/resume/stop/cancel`)
  reach the same controller methods as the frame toolbar and
  hotkeys. Record from the bar starts on the frame's current region
  (tracked from frame events, including the initial region) and
  keeps the window open on the recording view so the clock and
  transport stay visible; Record from the frame toolbar keeps the
  previous window behaviour. Starting a take from the bar while a
  result is shown discards the old spool, exactly as frame Record
  did; the saved GIF stays.
- **Elapsed clock:** the snapshot (`get_ui_state` /
  `ui-state-changed`) now carries `elapsedMs` and the frame region
  size. Recorded time comes from the session (paused intervals
  excluded), is republished about four times a second while
  recording (only when the window exists, so the frame-only idle
  path is unchanged), frozen at Stop, and set to the take duration
  when encoding finishes. The frontend interpolates between updates
  for a smooth mm:ss and shows the duration on the result (chip and
  metadata line). If recording was started from the frame with the
  window closed there is no clock until the window is opened — the
  native frame toolbar is unchanged.
- **Resolution preset dropdown:** 640×360 / 800×450 / 1280×720 /
  1920×1080, plus a Custom entry showing the actual size after a
  manual resize. Choosing a preset posts a new
  `FrameHandle::set_region_size` message; the frame applies it like
  a toolbar preset (in beta.2, clamped to the work area of the
  monitor the region's centre is on — excluding the taskbar, and
  not across to a neighbouring monitor — and ignored while resize
  is locked; beta.3 instead clamps presets to the monitor's full
  rect, see [UI_BETA3.md](UI_BETA3.md))
  and reports the applied size back as `RegionChanged`,
  which updates the dropdown and warnings. Sizes are validated in
  the controller, and the command reports an error (shown in the
  bar) when no frame is running in the process.
- **Warnings above the bar**, recomputed from region × frame rate ×
  quality as controls change:
  - large-file risk when the picture-data rate is at least 4×
    800×450 at 10 fps, the region is at least 1920×1080, or Sharp at
    15+ fps on at least 1280×720 (a milder size note from 2.5×).
    Ratios are data-rate arithmetic, not a promised file size —
    content decides the final size;
  - degraded quality for Small: output downscaled to half size
    (scale 0.5, e.g. 1920×1080 → 960×540, with the resulting
    dimensions shown) and frame rate capped at 10 fps, so fine
    text may soften;
  - frame-rate caps that make a selection ineffective (Small above
    10 fps, Balanced above 15 fps), and Sharp at high frame rates.
- **Kept:** single lazy window destroyed on close (kept while
  encoding, where progress and cancel live), no webview in the
  idle frame path, native frame behaviour (one added message,
  applied through the existing preset path), all previous commands
  and events, settings persistence and file format, snapshot as the
  single source of truth with no loading dead-ends. Vanilla
  TypeScript, no new dependencies.

## Verification (local)

- `npm run build` passes.
- `cargo fmt --all --check` clean; session/frame crates check and
  clippy for the Windows target; app crate clippy for the Windows
  target with the resource-compile step stubbed locally (`llvm-rc`
  absent on the VM; CI does the real build), as before.
- New unit test covers preset-size validation. Frontend behaviour
  (warnings, clock, dropdown) is exercised only by the browser
  preview states; there is no frontend test harness.

## Unproven / limitations (real Windows)

- The whole redesigned window on real Windows: bar transport against
  the live frame, preset dropdown resizing/clamping (including a
  1920×1080 preset on a smaller monitor), clock accuracy against
  the GIF duration across pause/resume, welcome dialog focus, and
  layout at small window sizes / high DPI.
- Recording started from the frame toolbar with the window closed
  has no elapsed indicator until the window is opened.
- Warning thresholds are heuristics from data rates; real file sizes
  depend on content and on encoder tuning, so wording stays
  qualitative ("can reach tens of megabytes").
