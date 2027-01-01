# UI shell — dotted rectangle and floating toolbar (0.2.0-beta.3)

> Superseded in part by 0.2.0-beta.4: result/gear now expand
> from the toolbar. See [UI_BETA4.md](UI_BETA4.md).

Beta.3 is a shell redesign only. The session state machine,
capture backends, spool, settings format and encoder are reused
unchanged; the beta.2 encoder is carried over as-is, so file sizes
for the same content are unchanged. The principle is one small
floating toolbar, icon-first, with everything else tucked away:
no main window during capture, settings behind a gear, and the
result as a small card rather than a workspace. Layout and
behaviour are identical on every platform; each platform uses its
own design language (see Platform notes).

This document describes the beta.3 shell. Earlier shell designs
are recorded in [UI_CONSOLIDATION.md](UI_CONSOLIDATION.md) and
[UI_REDESIGN.md](UI_REDESIGN.md) and are superseded by this one.
Tester-facing guidance is in [BETA.md](BETA.md).

## Surfaces (only four)

1. **Selection rectangle** — native, always on top, click-through
   interior. Dotted border, corner and edge handles, size readout,
   and an elapsed-seconds tag while recording. Independent of the
   toolbar; neither is attached to a window.
2. **Floating toolbar** — native, always on top, single row,
   draggable, rounded, with a translucent material per platform.
   The whole product during capture.
3. **Result card** — small lazy webview window after Stop:
   preview, facts, actions. Dismissible; Record again returns to
   rectangle + toolbar.
4. **Gear sheet** — compact lazy webview window for rare settings,
   help, diagnostics and recovery. Opens from the gear and closes
   back to the toolbar.

The webview exists only for surfaces 3 and 4, is created lazily,
and is destroyed on close, preserving the idle-RAM budget.

## Startup

- Launch goes straight to capture setup: the desktop dims, a
  crosshair invites drag-to-select, and the floating toolbar is
  present. No window opens.
- Dragging creates the dotted rectangle with a live size readout
  (for example `1280 × 720`). Releasing the drag leaves the
  rectangle in place with handles for adjustment. After a
  selection the overlay is hidden, so dragging outside the
  rectangle does not start another selection; a new selection is
  started with **Mode → Re-select area…** on the toolbar.
- If a previous region exists, it is restored instead of forcing a
  fresh drag; drag-select remains available via **Mode →
  Re-select area…**.
- First run only: a one-time small prompt above the toolbar
  ("Drag to select an area, then press Record"), with a
  don't-show-again option persisted in settings. It contains no
  settings and never blocks capture.
- Esc at startup exits cleanly. Relaunching while running raises
  the toolbar and rectangle (single instance).

## Selection rectangle

- Dotted border, dual-contrast so it stays visible on light and
  dark content, corner and edge handles, move by dragging the
  border, resize by handles, live size readout on the rectangle.
- The interior is click-through at all times, including while
  recording, so the recorded app stays usable.
- The rectangle is clamped to one monitor: dragging or
  resizing it towards a neighbouring monitor stops at the edge
  of its own monitor, and it stays wholly on that monitor
  rather than crossing or spanning monitors. Per-monitor DPI
  behaviour is unchanged from earlier betas.
- Presets and numeric size remain available from the toolbar
  preset dropdown for exact dimensions; applying one resizes the
  rectangle in place, centred where possible and clamped to the
  monitor. The applied size, not the requested size, is what the
  readout shows.
- While recording or paused, resizing is locked (handles hidden,
  with cursor and tooltip explaining why); moving remains allowed
  on floating-rectangle platforms.
- While recording, the border turns red and an elapsed-seconds tag
  (`● 00:07`) sits on the rectangle corner, updating every second.
  Paused shows the frozen time in amber. The tag is always visible
  during recording, regardless of toolbar position or focus.

## Floating toolbar

Single row, icon + label where space allows, a tooltip on every
control, and a drag handle at the left end. Idle layout:

    [drag] [mode ▾] [preset ▾ 1280×720] [● Record] [10 fps ▾]
    [Balanced ▾] [delay ▾] [cursor] [⚙] [✕]

- Record is the only strongly coloured element.
- **Mode selector: Region / Window / Full screen.** Region is the
  drag-selected dotted rectangle. Window highlights window bounds
  on hover and a click snaps the rectangle to that window, still
  adjustable; recording follows the region, so the rectangle stays
  put if the window moves during recording. Full screen covers
  the whole monitor, with a large-file warning in the toolbar
  before Record (4K especially) and quality/frame-rate guidance.
  All modes share the toolbar, live seconds, result card and
  data-integrity guards.
- **Delayed start:** Off / 3 s / 5 s selector. The countdown shows
  on the rectangle and the toolbar, Esc cancels, and recording
  starts after the delay.
- Preset dropdown: 640×360, 800×450, 1280×720, 1920×1080 and
  Custom (numeric entry), with warning subtitles in the menu
  itself: large presets warn about file size and downscale quality
  options warn about degraded quality. Warnings are part of the
  menu, not a separate dialogue.
- Frame-rate dropdown: 5/10/12/15/20 fps. Quality dropdown:
  Small / Balanced / Sharp, with the same warning subtitles as
  beta.2 (Small is half size; Sharp at large regions produces very
  large files).
- Cursor toggle shows or hides the cursor in the recording where
  the platform supports it.
- Quick settings apply immediately, persist, and take effect on
  the next recording; they lock while recording.
- The toolbar remembers its last position (a single position,
  not one per monitor) and avoids covering the rectangle's
  handles where it can. It can be dragged across monitors:
  while dragging, the clamp switches to the work area of
  whichever monitor the toolbar's centre is over, so it ends
  up wholly inside that monitor. If the natural toolbar is
  wider than that work area (small monitor, high scaling),
  its controls shrink uniformly to fit the work area, so
  Mode and every other control stay on that monitor and
  clickable (labels ellipsise; tooltips still name each
  control) instead of spilling off both sides. Outside a
  drag, placement is anchored on
  the tracked anchor work area, so morphing between narrow
  and wide layouts (countdown vs idle) or rescaling on a
  mixed-DPI monitor re-clamps within the same work area
  instead of bouncing between monitors. It stays always on
  top.

## Recording states

The toolbar morphs in place; nothing opens or closes.

- **Recording:** `[■ Stop] [⏸ Pause] [00:07] [~1.8 MB]`. Live
  seconds update every second in the toolbar and on the rectangle
  corner. The size figure is a spool-based estimate, labelled as
  approximate. The rectangle border is red and resizing is locked.
- **Paused:** `[▶ Resume] [■ Stop] [00:07 amber]`. Elapsed time
  excludes paused time, matching the GIF duration.
- **Encoding:** progress bar in the toolbar with Cancel; the
  rectangle hides. Cancelling keeps the spool and offers Retry or
  Discard.
- **Result:** the result card appears and the toolbar returns to
  its idle layout behind it.
- Hotkeys are unchanged: Ctrl+Alt+Shift+P pause/resume and
  Ctrl+Alt+Shift+S stop (Cmd+Option+Shift+P/S on macOS),
  registered only while recording where the platform allows.
- Errors appear as a small toast above the toolbar, never modal,
  except the save dialogue when ask-before-saving is enabled.

## Result card

Small card, preview on top, one facts line
(`1.8 MB · 7.2 s · 1280×720`, plus dropped-frame count when
non-zero and the existing soft size warnings), and actions in one
row: Copy, Open folder, Smaller (re-export), Record again,
Delete. Done/close keeps the saved file. Record again returns to
rectangle + toolbar with the previous region restored. Delete is
explicit and immediate. If the shell is closed (Esc or the
toolbar close button) while the card is open retaining a take —
for example after cancelling the save dialogue, with the
toolbar back to idle — the app stays running until the card is
closed, and quits then; closing the shell alone does not quit
while the card retains the take.

## Gear sheet

Rare settings only: save folder, ask-before-saving, hotkeys,
welcome-prompt toggle, help text, copy diagnostics, and recovery
offers for unfinished takes. One compact sheet that closes back to
the toolbar, with no tabs competing with capture. Recovery offers
keep their busy-state behaviour: cancelling a recovery save
dialogue releases the controls and keeps the offer.

## Keyboard and accessibility

- Native toolbar and rectangle: R record, P pause/resume,
  S stop, M cycles the capture mode (Region → Window →
  Full screen, idle only). While the selection overlay is open R/P/S do
  nothing — the overlay takes Esc (cancelling the
  selection) and M, which advances to the next mode, so
  cycling through the Window picker can continue to Full
  screen. Esc first closes the custom-size
  entry if that is open — even with the toolbar or
  rectangle focused and no selection or countdown running, Esc
  then closes the entry instead of quitting. Otherwise Esc
  cancels the selection or countdown; when idle (toolbar or
  rectangle focused, with no selection or countdown running)
  Esc closes the shell and quits CropLoop, unless the result
  card is open and still retaining a take (for example after
  cancelling the save dialogue, which leaves the toolbar idle
  with the take on the result card): then Esc closes the shell
  but the app stays running until the result card is closed,
  and quits then. Repeated keydown events are
  ignored for transport keys. Arrow keys nudge the rectangle by
  1 px (Shift: 10 px) when it has focus; numeric size entry
  remains the precise path.
- Webview surfaces (gear sheet, result card): Esc only closes that
  surface; it is not the native cancel action. A first Esc while
  an input is focused just leaves the field, and a first Esc
  while a Delete or recovery-discard confirmation is armed just
  cancels that confirmation; neither closes the surface, and a
  second Esc then closes it. In particular, Esc
  in the gear sheet while recording or paused closes the sheet and
  preserves the recording — it does not cancel or discard the
  take.
- Current limitation: per-control keyboard focus on the native
  toolbar is not implemented. The toolbar is drawn on one native
  window with no control traversal, so there is no visual-row focus
  order reaching individual controls (preset, frame rate, gear and
  the rest need a pointer). What exists is a focus ring around the
  whole toolbar, plus a tooltip on every control; keyboard control
  is limited to the transport keys, M, Esc and rectangle nudging
  above. Colour is never the only state signal: recording also
  changes the border style and shows the seconds tag, and paused
  shows a pause glyph.
- High-contrast mode: solid dual-contrast border, opaque toolbar
  surface, no dependence on translucency.
- Minimum hit targets follow platform guidance; handles are larger
  than their drawn size.

## Data integrity

The earlier review fixes are preserved exactly, re-expressed in
the new shell:

- Record is rejected while an unsaved spool-only take exists
  in the current process, however the intent was queued
  (toolbar button or R key); explicit Record again / Delete
  are the discard paths. Relaunching while running only
  raises the shell — it never queues a Record, and it does
  not resolve or discard the unsaved take: Record stays
  refused afterwards until the take is resolved as above.
  After a full restart
  the spool is a recovery offer and does not block recording.
- The toolbar stays locked while a save dialogue is open,
  including Retry and recovery dialogues; cancelling never deletes
  the take and always releases busy states.
- Recovering another spool is rejected while a different unsaved
  take exists.
- Settings saves wait for the definitive outcome before the
  acknowledged-settings base advances.
- Preset changes never use unconfirmed dimensions as the recording
  region, and never freeze the toolbar.
- Palette sampling covers retained frames including the final
  frame (encoder unchanged, regression tests retained).

## Migration from beta.2

- Settings file format and values carry over unchanged; the
  welcome-prompt and region-restore behaviours read existing keys
  where they exist. No action is needed on upgrade.
- The main-window code (views, bottom control bar) is removed;
  the result and gear surfaces reuse the existing lazy webview
  window at a smaller size. Session, capture, spool and encoder
  crates are untouched except for shell-facing intents.

## Platform notes

The toolbar is native on every platform, never a webview, with
the same layout, behaviour and icon semantics everywhere and
native rendering and materials per platform. Windows is the
beta.3 platform; the rest are planned later stages.

- **Windows:** Fluent-style surface — acrylic translucency,
  rounded corners (8 px), Segoe UI Variable, subtle separators
  and shadows, system accent colour, dark/light following Windows.
  Drawn natively rather than through a heavy UI runtime, to
  protect the installer-size and idle-RAM budgets.
- **macOS (planned):** vibrancy translucent panel, SF Pro, system
  accent, follows appearance. Rectangle as four native border
  windows plus handles.
- **Linux GNOME (planned):** Adwaita-style surface and typography,
  follows the system theme. **KDE (planned):** Breeze-style
  surface. Wayland keeps the portal-picker then still-frame
  region-selection flow (floating rectangles are not possible
  there); the same toolbar appears once a region exists, and the
  never-hide-without-verified-stop rule is unchanged. X11 gets the
  floating rectangle like Windows and macOS.

## Hardware retest focus

Startup dim + drag-select, restored region, handles and move,
preset exact size, Window and Full screen modes, delayed-start
countdown and Esc cancel, live seconds visible on the rectangle
and toolbar throughout recording, pause freeze, size-estimate
sanity, result card actions, gear sheet settings, welcome prompt
shown once, dark/light switch, high-DPI layout, and 1080p file
size unchanged from beta.2. The tester checklist in
[BETA.md](BETA.md) carries the full list.
