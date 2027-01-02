# CropLoop Windows beta — tester guide

CropLoop is a tiny, frame-first, direct-to-GIF screen recorder:
drag a dotted rectangle over what you want to show, press record on
the small floating toolbar, get a small, sharp GIF. No account, no
watermark, no upload, and no video formats — GIF only, done well.

This guide covers the Windows beta, **0.2.0-beta.6**, which is
**Windows only**. It keeps the resizable dotted selection
rectangle and one compact floating toolbar, with no main window
during capture, plus Region / Window / Full screen modes and a
delayed start (see [UI_BETA6.md](UI_BETA6.md)). Beta.6 makes
encoding toolbar-only and reworks Small / Make smaller around a
readable-quality floor: Small is now full resolution but less
smooth, so Small files are larger than the half-resolution
Small of earlier betas. macOS and Linux builds are planned for later stages
(see the staged delivery in [PLAN.md](PLAN.md)); agent mode
(a CLI/MCP front-end for AI agents, sharing the same recording core)
is planned for a later stage. Neither is in this build.

This is a beta. It has been tested in CI on virtual displays, not on
a wide range of real hardware — that is exactly what beta testers are
for. Please read the [known limitations](#known-limitations) before
filing bugs, and see the
[tester checklist](#tester-checklist-real-hardware-behaviours) for
the things we most need verified on real machines.

## Requirements

- Windows 10 version 2004 or later, or Windows 11.
- A primary monitor to record from (see limitations: this beta
  captures the primary monitor only).

## Installing

1. Go to the project's **GitHub Releases** page and find the
   `0.2.0-beta.6` release. (If you are reading this before that
   release is published, the installer will appear there once it is;
   check the Releases page rather than downloading CropLoop from
   anywhere else.)
2. Download the Windows installer (`.exe`) and the `SHA256SUMS` file
   from the same release.
3. **Verify the checksum** before running the installer. In
   PowerShell, from the folder you downloaded to:

   ```powershell
   Get-FileHash .\CropLoop*.exe -Algorithm SHA256
   ```

   Compare the hash with the matching line in `SHA256SUMS`. If they
   do not match, delete the download and fetch it again from the
   Releases page — do not run it.
4. Run the installer. It installs for your user account only.

### SmartScreen: "Windows protected your PC"

The beta installer is **not code-signed yet**, so Windows SmartScreen
will very likely show a blue "Windows protected your PC" dialog
saying the publisher is unknown. This is expected for this beta.

Why unsigned? Code signing costs money and requires an established
publisher identity; for a free, open-source beta we are
deferring that until there are users, and being upfront about it
instead. The source code is public (AGPL-3.0-or-later) and the
release is built by CI from that source.

To install anyway — **only if** you downloaded the installer from the
project's GitHub Releases page and the SHA256 checksum matches
`SHA256SUMS` as above:

1. In the SmartScreen dialog, click **More info**.
2. Click **Run anyway**.

If the checksum does not match, or you got the file from somewhere
else, do not use "Run anyway" — delete it and re-download from the
Releases page. Never bypass SmartScreen for a file whose source and
checksum you have not verified.

## Your first recording

There is no main window. Launching CropLoop goes straight to
capture setup: a dotted selection rectangle and a small floating
toolbar are the whole product during capture.

1. Launch CropLoop. The desktop dims and a crosshair invites you to
   drag to select an area; the floating toolbar is present from the
   start. If a previous region exists, it is restored instead; to
   select afresh, choose **Mode → Re-select area…** on the toolbar
   (dragging outside the rectangle does not start a new selection).
   On first run a one-time prompt above the toolbar says "Drag to select an area, then press Record", with a
   don't-show-again option; it contains no settings and never
   blocks capture. Esc at startup exits cleanly, and relaunching
   while CropLoop is running raises the toolbar and rectangle.
2. Position the rectangle: drag its border to move it, drag the
   corner/edge handles to resize, or pick a size preset
   (640×360 / 800×450 / 1280×720 / 1920×1080, or Custom numeric
   entry) from the toolbar dropdown. The size readout on the
   rectangle shows the applied size that will be recorded. The
   inside of the rectangle is click-through: you can use the app
   underneath normally. Keep the rectangle on your **primary
   monitor** in this beta.
3. Pick a capture mode on the toolbar if needed: **Region** (the
   rectangle as placed), **Window** (hover highlights a window,
   click snaps the rectangle to it; still adjustable afterwards),
   or **Full screen** (the whole monitor — heed the large-file
   warning in the toolbar before recording, especially at 4K).
   Note that Window mode records the region: if the window moves
   during recording, the rectangle stays where it was.
4. Optionally set a **delayed start** (Off / 3 s / 5 s). The
   countdown shows on the rectangle and the toolbar, and Esc
   cancels it.
5. Press **Record** on the toolbar. The border turns red and an
   elapsed-seconds tag (`● 00:07`) appears on the rectangle corner,
   updating every second; the same clock and an approximate size
   estimate show in the toolbar, which morphs in place to
   Stop / Pause. You can keep working in the app underneath and
   move the rectangle while recording — resizing is locked until
   you stop, and the cursor/tooltip says so.
6. **Pause / resume** from the toolbar, or with
   **Ctrl+Alt+Shift+P**. The tag freezes in amber; paused time is
   excluded from the GIF and from the clock.
7. **Stop** from the toolbar, or with **Ctrl+Alt+Shift+S**.
   CropLoop encodes the GIF with a progress bar in the toolbar
   that you can cancel; cancelling keeps the recording so you can
   Retry or Discard. Errors appear as a small toast above the
   toolbar, never as a blocking dialogue (except the save dialogue
   if ask-before-saving is on).
8. The toolbar expands in place into a **result panel** showing the preview and one facts line
   (file size, duration, dimensions, plus dropped-frame count when
   non-zero and any soft size warnings). From there: **Copy**,
   **Open folder**, **Smaller** (re-export at lower quality
   without re-recording), **Record again** (back to rectangle +
   toolbar with the previous region restored), **Delete**
   (asks for confirmation, then deletes the GIF and its
   temporary recording file), or **Done**. Done and Record
   again keep the saved GIF but discard the temporary recording
   file, so Smaller is no longer possible afterwards. Simply
   closing the card (its ✕, Esc, or the window close button)
   is different: it keeps both the GIF and the take, which can
   be reopened from **Last recording** in the gear sheet — see
   the quit note under Hotkeys for the one case where closing
   the card also quits CropLoop.

Recordings stop automatically at a safety limit (2 minutes by
default) and are saved rather than discarded. If CropLoop closes
unexpectedly mid-recording, the unfinished recording is offered for
recovery or discard on the next launch — it is never silently
deleted. While an unsaved take exists in the current session
(for example after cancelling the encoding or the save
dialogue, when no GIF was written yet), starting a new
recording is refused until you Retry to save it, or resolve
it with Done, Record again or Discard (the Delete button's
label when there is no GIF yet), so a take is never
overwritten by accident. Merely closing the result card does
not resolve it. This guard is per-session: after CropLoop
fully quits and restarts, the kept recording is a recovery
offer in the gear sheet instead, and a new recording is not
blocked — recover or discard the offer when you are ready.

### Hotkeys

| Hotkey | Action | When |
| --- | --- | --- |
| Ctrl+Alt+Shift+P | Pause / resume | While recording only |
| Ctrl+Alt+Shift+S | Stop | While recording only |
| R / P / S | Record / pause-resume / stop | Toolbar or rectangle focused |
| M | Cycle capture mode (Region → Window → Full screen) | Toolbar or rectangle focused, idle |
| Esc | Close the custom-size entry if it is open; otherwise cancel selection or countdown; when idle, close the shell (quitting, unless a result card is still open — see note below); while recording, paused or encoding it does nothing | Native toolbar / rectangle / selection overlay |
| Esc | First press leaves a focused input, or cancels an armed Delete/recovery-discard confirmation, without closing; otherwise close the gear sheet or result card only — while encoding this collapses back to the toolbar, where progress and Cancel live (only with no live toolbar does the panel stay open showing progress and Cancel itself), and when the shell was already closed with the card open, closing the card quits CropLoop (see note below) | Webview surface focused |
| Arrow keys | Nudge rectangle 1 px (Shift: 10 px) | Rectangle focused |

While the selection overlay is open, R/P/S do nothing; the
overlay takes Esc (cancelling the selection) and M, which
advances to the next capture mode — cycling through Window
opens its picker, and pressing M again moves on to Full
screen instead of being trapped in the picker. The
pause/stop hotkeys are registered only while a recording is in
progress and released when it stops, so they do not clash with your
other apps the rest of the time. Both are configurable in the gear
sheet. Esc behaves differently by surface: on the native toolbar,
rectangle or selection overlay it first closes the custom-size
entry if that is open — even with the toolbar or rectangle
focused and no selection or countdown running, Esc then closes
the entry instead of quitting. Otherwise it cancels the
selection or countdown (at startup, with no previous region to
restore, cancelling the selection exits), and when idle
(toolbar or rectangle focused, with no selection or countdown
running) it closes the shell, exactly like the toolbar's ✕
button. While recording, paused or encoding, native Esc does
nothing, so a stray keypress cannot discard a take; the
toolbar has no ✕ in those states either.

Closing the shell (Esc when idle, or the toolbar ✕) normally
quits CropLoop. The exception is when the result card (or gear
sheet) is still open holding a take — for example after
cancelling the save dialogue, which leaves the toolbar idle
with the take on the result card. Then closing the shell hides
the rectangle and toolbar but CropLoop stays running behind
the card. From there, **Done** or closing the card (✕ / Esc /
window close) quits CropLoop, while **Record again** and
**Delete/Discard** bring the rectangle and toolbar back
instead of quitting. If the card was already closed with a
take retained, closing the shell quits straight away; the
saved GIF stays, and an unsaved take's temporary file is left
for the recovery offer on next launch rather than deleted.

In a webview surface (the gear sheet or result card) Esc only
closes that surface and never discards a take — with these
exceptions: a first Esc while an input is focused (save
folder, hotkeys) just leaves the field, and a first Esc while
a Delete or recovery-discard confirmation is armed just
cancels that confirmation; neither closes the surface, and a
second Esc then closes it. While encoding, Esc collapses
the panel back to the toolbar, where progress and Cancel
live — encoding progress is toolbar-only and opens nothing.
The exception is when there is no live toolbar (for example
Make smaller or Retry from a result card left open after the
shell closed, or recovering a recording from the gear sheet
with no shell): then the panel stays open and shows the
progress and Cancel itself, since it is the only surface
left. And in the shell-already-closed case above, closing
the card is what quits. In particular, Esc in the gear
sheet while recording or paused closes the sheet and
preserves the recording — it does not cancel or discard the take.
If another app already owns one of them,
CropLoop reports the conflict and recording continues — use the toolbar buttons instead,
or pick different hotkeys in the gear sheet (the ⚙ button on the
toolbar).

### Where GIFs are saved

By default, recordings auto-save to **`Pictures/CropLoop/`** with
timestamped names like `CropLoop_20261230_171300.gif`.

Everyday controls live on the floating toolbar: capture mode,
resolution preset, frame rate (5/10/12/15/20/24/30 fps, default 10),
quality preset (Small / Balanced / Sharp), delayed start and
cursor visibility. Quick settings apply immediately, persist
across restarts, and take effect from the next recording; they
lock while recording. The resolution preset resizes the rectangle
in place, and the previous region is restored on the next launch.
Warnings are subtitles in the menus themselves: large presets and
Full screen warn about file size (large region, high frame rate
and Sharp together produce very large GIFs), and Small warns that
it keeps full size but is less smooth. Check them before recording a large region.

Rare settings live behind the gear (⚙) on the toolbar: save
folder, ask-before-saving, hotkeys, the welcome-prompt toggle,
help, copy diagnostics, and recovery offers for unfinished takes.
The gear sheet normally closes back to the toolbar; Esc in the
sheet closes it only, preserving any recording in progress
(encoding progress is on the toolbar only and opens
nothing, except with no live toolbar, when the panel shows
progress and Cancel itself; if the shell was already closed
behind an open card, closing the sheet quits — see the Esc
note under Hotkeys).

Tick **"Ask before saving"** in the gear sheet if you would rather
choose the file each time: after Stop, a standard Windows save
dialogue picks the GIF path before encoding. Cancelling the
dialogue keeps the recording on the result card (Retry to
choose again, or Discard to delete the kept recording) and
releases the toolbar back to idle. While that result card is
still open retaining the take, Esc or the toolbar's ✕ closes
the shell (rectangle and toolbar) but CropLoop stays running
behind the card: Done or closing the card then quits, while
Record again or Discard brings the shell back instead.

To be clear about the result-card actions: **Done** and
**Record again** keep the saved GIF, discard the temporary
recording file (so Make smaller is no longer possible) and return
to the rectangle and toolbar — unless the shell was already
closed as above, in which case Done quits and Record again
brings the shell back. **Delete** (labelled **Discard** when
no GIF was written yet) asks for confirmation, then deletes
the GIF and/or the kept recording and returns to the shell,
bringing it back if it was closed. Merely **closing** the
card (✕ / Esc / window close) keeps the saved file and the
take for **Last recording** in the gear sheet, and returns to
the shell — unless the shell was already closed, in which
case closing the card quits CropLoop. The toolbar's ✕ quits
when idle, subject to that same open-card exception.
**Copy diagnostics** in the gear sheet
puts plain-text diagnostics (version, Windows build, capture
backend/border status, settings, recent errors) on the clipboard
for bug reports; review it before sharing.

## Privacy

CropLoop is local-only:

- No telemetry, no analytics, no account, no network use.
- Recordings are captured, spooled and encoded on your machine, and
  saved to the folder you chose. Nothing is uploaded anywhere.
- The temporary recording spool lives in CropLoop's local cache
  folder, is used for re-export and crash recovery, and is deleted
  when you choose Done, Record again or Delete/Discard for
  the take (Done and Record again keep the saved GIF; Delete
  removes it too). Merely closing the result card keeps the
  saved GIF and the take, and an unsaved take is never
  silently deleted — in the same session it blocks a new
  recording until you Retry, or explicitly resolve it with
  Done, Record again or Discard; after a full restart it is
  a recovery offer instead and does not block recording.

Because recordings can contain anything on your screen, take the
same care sharing GIFs (and bug reports) as you would with
screenshots.

## Known limitations

Honest list for 0.2.0-beta.6:

- **Windows only.** No macOS or Linux build yet; they are later
  stages. Agent mode (CLI/MCP/headless) is also planned for a later
  stage and is not in this build.
- **Unsigned installer.** SmartScreen will warn; see the walkthrough
  above. There is no auto-update in this beta — check GitHub
  Releases for newer builds.
- **Primary monitor only.** The capture source is the primary
  monitor. Place the frame there; recording regions on other
  monitors is not supported yet, and multi-monitor / mixed-DPI
  behaviour is unproven on real hardware. The floating toolbar
  itself can be dragged onto another monitor (see the tester
  checklist), but that does not move the capture source: keep
  the rectangle on the primary monitor. Window mode records the
  snapped region, so the rectangle does not follow a window that
  moves during recording, and Full screen at 4K produces very
  large GIFs unless quality/frame rate are lowered.
- **GIF only.** No MP4/WebM or other video formats, no audio, no
  webcam. A GIF editor may come later; there is none in this beta.
- Click highlights are on by default (gear toggle): a ring at
  each click is composited into the GIF. Cursor shown or hidden
  separately.
- **A yellow capture border may be visible** around the recorded
  region while recording. Removing it needs a consent capability
  the unpackaged beta installer is not expected to have, so the
  border staying is the expected outcome for now; it should not be
  part of the saved GIF, but screen-edge regions are unproven.
- **HDR and protected content are unproven** on real displays:
  HDR colour accuracy may be off, and protected (DRM) video may
  record as black frames.
- **Performance on real hardware is unmeasured**: recording CPU,
  toolbar/result-card memory use, and encode time after Stop on
  mid-range laptops still need beta measurements. The design budgets are in
  [PLAN.md](PLAN.md) §4; treat them as targets, not guarantees, for
  this beta.
- **No per-control keyboard traversal on the native toolbar yet.**
  Keyboard support there is the transport keys (R / P / S), M (cycle
  capture mode), Esc and
  arrow-key nudging, with a focus ring around the whole toolbar and
  tooltips on controls; there is no visual-row focus order reaching
  individual controls such as the preset, frame-rate or gear
  controls, so those need a pointer in this beta.
- Hotkey conflicts, clipboard paste into various apps, relaunching
  CropLoop while recording, display disconnect/scale changes
  mid-recording, and very long recordings are implemented but not
  yet verified across real machines and app combinations.

## Reporting bugs

Please report bugs as **GitHub issues** on the project repository
(use the bug report template). A useful report includes:

- CropLoop version (e.g. 0.2.0-beta.6) and where you downloaded it.
- Windows version and build (Settings → System → About, or run
  `winver`).
- The output of **Copy diagnostics** in the gear sheet (review it
  first —
  it includes your save-folder path and recent error messages).
- Steps to reproduce, what you expected, and what actually happened.
- Capture mode, region size, frame rate and quality preset;
  whether the cursor was shown and a delayed start was used.
- Display setup: number of monitors, resolution and scaling (DPI)
  per monitor, HDR on or off, and whether the rectangle was on the
  primary monitor.

**Privacy reminder:** do not attach recordings or screenshots that
contain sensitive content (passwords, private messages, personal
data, confidential work). Reproduce the problem with harmless content
if you need to attach a GIF at all; a description is often enough.

Feature requests are welcome via the feature request template —
tell us the use case, whether it is for human use or for an AI agent
driving CropLoop, and which platform you need it on.

## Tester checklist: real-hardware behaviours

CI runs on virtual displays, so the following can only be verified
by people with real machines. If you try any of these, please report
what happened (pass or fail) in a GitHub issue with your Windows
version/build and display setup:

- [ ] **Install / SmartScreen:** installer runs after More info →
      Run anyway; checksum matched `SHA256SUMS`; app launches
      straight to capture setup with no main window.
- [ ] **Startup and drag-select:** desktop dims, crosshair drag
      creates the dotted rectangle with a live size readout,
      releasing leaves handles for adjustment, **Mode → Re-select
      area…** starts a new selection (dragging outside the rectangle
      does not), Esc at startup exits cleanly, and the
      first-run prompt appears once (and not again after
      don't-show-again).
- [ ] **Restored region:** quit and relaunch; the previous region
      is restored rather than forcing a fresh drag, and **Mode →
      Re-select area…** still works. Relaunching while running
      raises the toolbar and rectangle instead of opening a second recorder.
- [ ] **Rectangle handling:** move by the border, resize by corner
      and edge handles, arrow-key nudge (1 px, Shift 10 px),
      interior click-through into the app underneath, dotted border
      readable on light and dark content, rectangle clamped to one
      monitor.
- [ ] **Floating toolbar:** drag it around, including across
      to another monitor — the toolbar can cross: it is clamped
      fully inside the work area of whichever monitor its centre
      is over, so once the centre crosses a monitor boundary the
      clamp switches to that monitor's work area and the toolbar
      ends up wholly inside it (it does not straddle the edge,
      and it is not confined to the monitor where the drag
      started). On a monitor narrower than the natural
      toolbar (small monitor, high scaling) the controls
      shrink to fit that work area instead of spilling off
      both sides: every control, Mode included, stays visible
      and clickable on that monitor (labels may ellipsise),
      it stays on that monitor as it morphs narrow/wide
      rather than jumping to a neighbour, and the M key
      cycles the capture mode as a keyboard fallback. (There
      is no centred-spill state to check any more; centring
      only ever applied to a toolbar that could not fit, and
      fitting replaces it.) Its last position is remembered as a single
      position, not one per monitor, and on relaunch it is
      restored clamped into the work area of the monitor
      containing (or nearest) that position,
      tooltips on every control, preset dropdown
      applies exact sizes (readout shows the applied size) with
      large-file warnings in the menu, quality menu describes Small
      as full size but less smooth, quick settings persist across a restart
      and lock while recording, dark/light follows Windows.
- [ ] **Capture modes:** Region as placed; Window hover highlight
      and click snap (rectangle still adjustable, and stays put if
      the window moves mid-recording); Full screen covers the
      monitor with the large-file warning shown before Record.
- [ ] **Delayed start:** 3 s and 5 s countdowns visible on the
      rectangle and toolbar, recording starts after the delay, Esc
      cancels the countdown without recording.
- [ ] **Live seconds:** elapsed tag on the rectangle corner and
      toolbar clock update every second throughout recording and
      stay visible regardless of toolbar position/focus; border red
      while recording; approximate size estimate is sane against the
      final file size.
- [ ] **Pause/resume timing:** pause for a known interval (say
      10 seconds) mid-recording; the tag and clock freeze in amber,
      and the GIF's duration and motion exclude the paused time
      with no jump or freeze.
- [ ] **Expanded result/gear panel:** expands from the toolbar, same width, Esc collapses; preview and facts line
      correct; Copy, Open folder, Smaller, Record again (previous
      region restored), Delete (confirmation, then GIF gone) and
      Done all behave; Done/Record again keep the saved file but
      discard the temporary recording (Smaller no longer
      possible), while merely closing the card (✕/Esc) keeps the
      take reopenable from Last recording. With the card open,
      closing the shell (toolbar ✕ or idle Esc) leaves CropLoop
      running behind the card: Done or closing the card then
      quits, Record again/Delete bring the shell back. Gear
      sheet settings (save folder,
      ask-before-saving, hotkeys, welcome toggle), help and copy
      diagnostics work and close back to the toolbar. With the gear
      sheet open during a recording, Esc closes the sheet only and
      the recording continues (it is not cancelled or discarded).
- [ ] **Unsaved-take guard:** with an unsaved take present in
      the current session, Record (toolbar button or R key)
      is refused until Retry, Done, Record again or Discard
      resolves it (merely closing the card does not);
      cancelling a save dialogue keeps the take and unlocks
      the toolbar. Relaunching while CropLoop is still
      running only raises the toolbar and rectangle — it does
      not start a recording and does not resolve the take, so
      Record is still refused after the relaunch until the
      take is resolved. After fully
      quitting and restarting, Record is not refused:
      the kept recording appears as a recovery offer in the
      gear sheet instead.
- [ ] **File size / Small quality:** a 1920×1080 recording at
      Balanced keeps text crisp at about the expected size; Small
      records at full 1920×1080 (not half resolution) with readable
      colours and text, giving up smoothness instead, so its file
      is larger than half-resolution Small in earlier betas — that
      is intended, not a regression. Make smaller from the result
      card writes a labelled copy (same dimensions, or half
      dimensions) and keeps the original. If a copy does not
      come out strictly smaller, CropLoop removes it, keeps the
      original and says no copy was made — that is intended,
      not a failure.
- [ ] **Multi-monitor / DPI:** with monitors at different
      scaling, drag and resize the rectangle towards a
      neighbouring monitor and confirm it stops at the edge of
      its own monitor and stays wholly on that monitor — it is
      clamped there and cannot be dragged or resized across
      onto the other monitor (unlike the toolbar, which can be
      dragged across and then clamps to the destination
      monitor's work area). With the toolbar near a monitor
      boundary, start a delayed recording and cancel the
      countdown with Esc: the toolbar may re-clamp inside its
      monitor as it morphs narrow/wide, but it should not jump
      to the neighbouring monitor or bounce between them. No
      tearing; region stays where
      you put it; and at the primary monitor's DPI scaling the
      rectangle handles, size readout and toolbar stay usable
      and correctly sized. (Recording itself is primary-monitor
      only in this beta.)
- [ ] **HDR display:** record with HDR on; check colours in the GIF
      against the screen.
- [ ] **Protected content:** record a region showing protected
      video; note whether the GIF is black and whether CropLoop
      warns you.
- [ ] **Capture border:** is a yellow border shown while recording?
      Any consent prompt? Does the border appear inside the saved
      GIF?
- [ ] **Screen-edge regions:** rectangle flush against each screen
      edge and corner; toolbar reachable; GIF contains exactly the
      framed region.
- [ ] **Recording CPU/RAM:** Task Manager figures while recording
      roughly 800×450 at 10 fps, idle with rectangle + toolbar
      shown, and with the result card open; note your CPU model.
- [ ] **Hotkey conflicts:** Ctrl+Alt+Shift+P/S while your usual apps
      are running; any conflict message; custom hotkeys from the
      gear sheet; R/P/S, M and Esc with the toolbar/rectangle focused.
- [ ] **Clipboard:** Copy from the result card, then paste into
      Explorer and into a browser (e.g. a web upload/comment box).
- [ ] **Relaunch while recording:** launch CropLoop again
      mid-recording; you should get back to the recording's stop UI,
      not a second recorder.
- [ ] **Long recording:** record for the full 2-minute safety limit;
      check the auto-stop, encode time, file size and playback
      duration. Also cancel encoding and check Retry/Discard.
- [ ] **Display change mid-recording:** change resolution/scaling,
      or disconnect a display, while recording; the take should stop
      cleanly and save rather than crash or corrupt.
- [ ] **Recovery:** kill CropLoop mid-recording (Task Manager → End
      task), relaunch, and check the recovery offer in the gear
      sheet produces a usable GIF.

Thank you for testing — reports from real hardware are what turn
this beta into a release.
