# CropLoop Windows beta — tester guide

CropLoop is a tiny, frame-first, direct-to-GIF screen recorder:
place the frame over what you want to show, press record, get a
small, sharp GIF. No account, no watermark, no upload, and no video
formats — GIF only, done well.

This guide covers the first public beta, **0.2.0-beta.2**, which is
**Windows only**. macOS and Linux builds are planned for later
stages (see the staged delivery in [PLAN.md](PLAN.md)); agent mode
(a CLI/MCP front-end for AI agents, sharing the same recording core)
is planned after this beta. Neither is in this build.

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
   `0.2.0-beta.2` release. (If you are reading this before that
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
publisher identity; for a first free, open-source beta we are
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

1. Launch CropLoop. On first run a short welcome dialog appears
   (tick "Don't show this again" to skip it next time). A
   transparent frame with a toolbar above it appears. The inside
   of the frame is click-through: you can use the app underneath
   normally.
2. Position the frame: drag its border to move it, drag the border
   edges/corners to resize, use a size preset (800×450, 1280×720,
   640×360), or type a width × height in the toolbar and press
   Enter. The size readout shows the region that will be recorded.
   Keep the frame on your **primary monitor** in this beta.
3. Press **Record** in the frame toolbar, or in the control bar at
   the bottom of the CropLoop window. The border turns red while
   recording (amber while paused, blue when idle), and the control
   bar clock shows the recorded time as mm:ss. You can keep
   working in the app underneath, and you can move the frame while
   recording — resizing is locked until you stop, and the toolbar
   says so.
4. **Pause / resume** from the control bar or toolbar, or with
   **Ctrl+Alt+Shift+P**. Paused time is excluded from the GIF and
   from the clock.
5. **Stop** from the control bar or toolbar, or with
   **Ctrl+Alt+Shift+S**. **Cancel** in the control bar (or
   **Esc**) discards the take instead. In the CropLoop window,
   **R** / **P** / **S** / **Esc** also record / pause / stop /
   cancel.
6. CropLoop encodes the GIF (with a progress bar you can cancel;
   cancelling keeps the recording so you can retry) and shows the
   preview above the control bar: duration, file size, dimensions
   and dropped-frame count. From there you can
   **Re-export smaller**
   (steps the quality down, or halves the frame rate if already at
   the smallest setting, without re-recording), **Copy file**,
   **Copy path**, **Open folder**, **Delete**, or **Record again**.

Recordings stop automatically at a safety limit (2 minutes by
default) and are saved rather than discarded. If CropLoop closes
unexpectedly mid-recording, the unfinished recording is offered for
recovery or discard on the next launch — it is never silently
deleted.

### Hotkeys

| Hotkey | Action | When |
| --- | --- | --- |
| Ctrl+Alt+Shift+P | Pause / resume | While recording only |
| Ctrl+Alt+Shift+S | Stop | While recording only |
| Esc | Cancel take (or close when idle) | Frame focused |

The pause/stop hotkeys are registered only while a recording is in
progress and released when it stops, so they do not clash with your
other apps the rest of the time. Both are configurable in Settings.
If another app already owns one of them, CropLoop reports the
conflict and recording continues — use the toolbar buttons instead,
or pick different hotkeys in Settings.

### Where GIFs are saved

By default, recordings auto-save to **`Pictures/CropLoop/`** with
timestamped names like `CropLoop_20261230_171300.gif`. The control
bar at the bottom of the CropLoop window holds the everyday
settings. Frame rate (5/10/12/15/20 fps, default 10), quality
preset (Small / Balanced / Sharp), cursor visibility, save folder
and "ask before saving" are saved as soon as they change and
applied from the next recording. The resolution preset
(640×360 / 800×450 / 1280×720 / 1920×1080) is the exception: it
applies immediately by resizing the frame, is not persisted, and
restarting CropLoop restores the default 800×450.
Warnings above the bar flag combinations likely to produce a very
large GIF (large region, high frame rate, Sharp) and the
downscaling Small quality applies (output scaled to half size,
frame rate capped at 10 fps, 8 fps on busy screens), so check them before recording a
large region. Hotkeys and the welcome-dialog option live in
Settings.

Tick **"Ask before saving"** in the control bar if you would rather
choose the file each time: after Stop, a standard Windows save
dialog picks the GIF path before encoding. Cancelling the dialog
keeps the recording — use Retry encode in the Recording view to
choose again, or Delete to discard it.

Everything lives in the single CropLoop window: preview above the
control bar, with Recording / Settings / Help / Diagnostics /
Recovery access in the bar itself. Afterwards, reopen the window
from the frame toolbar's settings button, or by launching CropLoop
again with `--settings` while it is running. Closing the window
just closes the window — close the frame to quit.
**Copy diagnostics** in the Diagnostics view puts plain-text diagnostics
(version, Windows build, capture backend/border status, settings,
recent errors) on the clipboard for bug reports; review it before
sharing.

## Privacy

CropLoop is local-only:

- No telemetry, no analytics, no account, no network use.
- Recordings are captured, spooled and encoded on your machine, and
  saved to the folder you chose. Nothing is uploaded anywhere.
- The temporary recording spool lives in CropLoop's local cache
  folder, is used for re-export and crash recovery, and is deleted
  when you choose Done, Record again or Delete for the take.
  Merely closing the CropLoop window keeps the take available when
  you reopen it.

Because recordings can contain anything on your screen, take the
same care sharing GIFs (and bug reports) as you would with
screenshots.

## Known limitations

Honest list for 0.2.0-beta.2:

- **Windows only.** No macOS or Linux build yet; they are later
  stages. Agent mode (CLI/MCP/headless) is also planned after this
  beta and is not in this build.
- **Unsigned installer.** SmartScreen will warn; see the walkthrough
  above. There is no auto-update in this beta — check GitHub
  Releases for newer builds.
- **Primary monitor only.** The capture source is the primary
  monitor. Place the frame there; recording regions on other
  monitors is not supported yet, and multi-monitor / mixed-DPI
  behaviour is unproven on real hardware.
- **GIF only.** No MP4/WebM or other video formats, no audio, no
  webcam. A GIF editor may come later; there is none in this beta.
- **Click highlights are not in yet**, and cursor/click overlay
  metadata is not composited into the GIF. The cursor itself can be
  shown or hidden.
- **A yellow capture border may be visible** around the recorded
  region while recording. Removing it needs a consent capability
  the unpackaged beta installer is not expected to have, so the
  border staying is the expected outcome for now; it should not be
  part of the saved GIF, but screen-edge regions are unproven.
- **HDR and protected content are unproven** on real displays:
  HDR colour accuracy may be off, and protected (DRM) video may
  record as black frames.
- **Performance on real hardware is unmeasured**: recording CPU,
  result-window memory use, and encode time after Stop on mid-range
  laptops still need beta measurements. The design budgets are in
  [PLAN.md](PLAN.md) §4; treat them as targets, not guarantees, for
  this beta.
- Hotkey conflicts, clipboard paste into various apps, relaunching
  CropLoop while recording, display disconnect/scale changes
  mid-recording, and very long recordings are implemented but not
  yet verified across real machines and app combinations.

## Reporting bugs

Please report bugs as **GitHub issues** on the project repository
(use the bug report template). A useful report includes:

- CropLoop version (e.g. 0.2.0-beta.2) and where you downloaded it.
- Windows version and build (Settings → System → About, or run
  `winver`).
- The output of **Copy diagnostics** in Settings (review it first —
  it includes your save-folder path and recent error messages).
- Steps to reproduce, what you expected, and what actually happened.
- Region size, frame rate and quality preset; whether the cursor
  was shown.
- Display setup: number of monitors, resolution and scaling (DPI)
  per monitor, HDR on or off, and whether the frame was on the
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
      Run anyway; checksum matched `SHA256SUMS`; app launches.
- [ ] **Multi-monitor / DPI:** frame drag and resize across monitors
      with different scaling; no tearing; region stays where you put
      it. (Recording itself is primary-monitor only in this beta.)
- [ ] **HDR display:** record with HDR on; check colours in the GIF
      against the screen.
- [ ] **Protected content:** record a region showing protected
      video; note whether the GIF is black and whether CropLoop
      warns you.
- [ ] **Capture border:** is a yellow border shown while recording?
      Any consent prompt? Does the border appear inside the saved
      GIF?
- [ ] **Screen-edge regions:** frame flush against each screen edge
      and corner; toolbar reachable; GIF contains exactly the framed
      region.
- [ ] **Recording CPU/RAM:** Task Manager figures while recording
      roughly 800×450 at 10 fps, and with the CropLoop window open;
      note your CPU model.
- [ ] **Hotkey conflicts:** Ctrl+Alt+Shift+P/S while your usual apps
      are running; any conflict message; custom hotkeys from
      Settings.
- [ ] **Clipboard:** Copy file, then paste into Explorer and into a
      browser (e.g. a web upload/comment box); Copy path pasted as
      text.
- [ ] **Relaunch while recording:** launch CropLoop again
      mid-recording; you should get back to the recording's stop UI,
      not a second recorder.
- [ ] **Long recording:** record for the full 2-minute safety limit;
      check the auto-stop, encode time, file size and playback
      duration.
- [ ] **Pause/resume timing:** pause for a known interval (say
      10 seconds) mid-recording; the GIF's duration and motion
      should exclude the paused time with no jump or freeze, and
      the control-bar clock should pause too.
- [ ] **Control bar:** record / pause / resume / stop / cancel
      from the bar (and R/P/S/Esc in the window); elapsed clock
      counts mm:ss while recording; resolution dropdown resizes
      the frame (and shows Custom after a manual resize); warnings
      appear for 1920×1080 / Sharp / high frame rate and for Small
      downscaling; quick settings other than the resolution preset
      persist across a restart, while the resolution preset applies
      immediately, is not persisted, and a restart restores the
      default 800×450.
- [ ] **Display change mid-recording:** change resolution/scaling,
      or disconnect a display, while recording; the take should stop
      cleanly and save rather than crash or corrupt.
- [ ] **Recovery:** kill CropLoop mid-recording (Task Manager → End
      task), relaunch, and check the recovery offer produces a
      usable GIF.

Thank you for testing — reports from real hardware are what turn
this beta into a release.
