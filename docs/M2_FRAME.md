# M2 — Native frame (Windows)

Milestone M2 of [WINDOWS_BETA_PLAN.md](WINDOWS_BETA_PLAN.md): the
native capture frame. No capture/recording yet (M3/M4) — the frame
emits intents (Record/Pause/Resume/Stop/Cancel/Close/RegionChanged)
and the app decides what they mean.

## Design

New crate `crates/croploop-frame`, no Tauri dependency:

- **Platform-independent core** (`src/lib.rs`): `FrameState`
  (Idle/Recording/Paused), `FrameIntent`, state-transition
  validation, presets (800×450, 1280×720, 640×360), DPI-scaled
  metrics (8 px border / 40 px toolbar at 96 DPI, Spike 1 values),
  window↔region geometry, toolbar layout + hit-testing, resize
  with minimum size (160×90), clamp-to-work-area. Unit-tested on
  Linux (7 tests).
- **Windows** (`src/windows.rs`, `windows` crate 0.58 as in
  Spike 1): borderless always-on-top popup window shaped by
  `SetWindowRgn` to border + toolbar only.
- **Other platforms**: stub returning `FrameError::Unsupported`
  until macOS (stage 2), Wayland (stage 3), X11 (stage 4).

## How click-through works

The recorded interior is excluded from the window region, so it is
**not part of the window at all**. The OS delivers interior clicks
to the app underneath by construction — no hit-test forwarding.
`HTTRANSPARENT` is deliberately never used (it only forwards
within the same thread; plan §5). Spike 1 proved this mechanism:
100/100 interior clicks via real `SendInput`, 1.62 MB.

The toolbar sits above the border, outside the recorded area:
GDI-drawn Record/Pause/Stop/Cancel buttons, preset labels,
numeric width×height edit boxes (native `EDIT` controls, Enter or
focus-loss applies), Close. Border is dual-contrast (white outer
line, black inner line) with the state colour between: steel blue
idle, red recording, amber paused. While recording/paused the
presets are replaced by a "resize locked" hint and border drags
move the frame instead of resizing (frame movable while
recording, resize locked — plan §3). Esc cancels a take, or
closes when idle.

Drag/resize are manual (mouse capture + `SetWindowPos`), not
`WM_NCHITTEST` sizing codes, so border clicks are visible to the
frame and resize-lock behaviour is fully ours. Region is clamped
to the nearest monitor's work area on move/resize/preset/numeric
entry. Per-monitor DPI awareness V2; `WM_DPICHANGED` rescales
border/toolbar while keeping the recorded region size.

The window is shown with `SW_SHOWNOACTIVATE` so it does not steal
focus from the app being recorded; clicking the toolbar activates
it (needed for the numeric edits).

## App integration

On Windows, `src-tauri` shows the native frame by default — no
webview is created in the frame path. `--settings` or
`CROPLOOP_SETTINGS=1` opens the Tauri placeholder; non-Windows
falls back to Tauri. Frame intents are logged until M4 wires them
to capture + spool.

## Budgets / acceptance

`crates/croploop-frame/examples/frame_selftest.rs` replicates the
Spike 1 test against the product frame in CI (windows-app job):
target window under a 500×440 frame (region 484×384, 8 px border,
40 px toolbar), 100 interior clicks (50 normal + 50 fast-entry
teleport+click in one `SendInput` batch), 10 border + 10 toolbar
clicks counted via `FrameClicked` intents, hit-test diagnostics,
peak working set ≤60 MB, cold start (process start → frame shown)
≤1 s. JSON verdict on stdout, nonzero exit on failure.

## Unproven

- Multi-monitor and per-monitor DPI *changes* while dragging,
  drag/resize tearing — CI has one virtual display; real-hardware
  checklist (beta testers).
- Toolbar look/feel, hover states, button tooltips, keyboard
  accessibility of the GDI toolbar (numeric edits are native and
  keyboard-accessible; buttons are mouse-only until M4 hotkeys).
- Frame at screen edges (toolbar above region can clamp against
  the work-area top; region stays in bounds, toolbar may overlap
  the region's top border area on very small work areas).
- Cold-start/RAM numbers are from the self-test process (frame
  only), not the full Tauri-linked app binary; app idle RAM with
  frame shown is measured at M4/M5 budget audit.
