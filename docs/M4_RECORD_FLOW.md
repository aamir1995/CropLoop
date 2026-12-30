# M4 — Record flow + result window

Milestone M4 of [WINDOWS_BETA_PLAN.md](WINDOWS_BETA_PLAN.md): the
frame (M2), capture (M3) and engine (M1) wired into an actual
recorder. GIF-only, AGPL, no telemetry, no network.

## Architecture

```
native frame (Win32 thread) ──intents──▶ controller thread
hotkey thread (recording only) ────────▶   │ owns Settings +
Tauri commands ────────────────────────▶   │ RecordSession<Wgc>
                                           ▼ pump(16ms) loop
capture ─▶ hold-newest limiter ─▶ byte-capped queue ─▶ spool writer
Stop ─▶ encode worker thread ─▶ result window (lazy Tauri webview)
```

- **`crates/croploop-session`** (new engine crate, no Tauri):
  platform-independent record session. State machine
  Idle/Recording/Paused/Encoding/Result; capture → hold-newest
  limiter (FPS presets 5/10/12/15/20, default 10) → byte-capped
  queue (incoming frames dropped and counted when full, timestamps
  still advance) → spool writer. Pause excludes paused time from
  presentation timestamps; resume emits immediately. Stop flushes
  the limiter and finalizes the spool with the stop clock, then
  encodes from the spool with progress + cancel — cancel deletes
  the partial GIF, keeps the spool, and retry re-encodes.
  Re-export smaller steps quality down (Sharp → Balanced → Small;
  already Small thins to half frame rate) and only replaces the
  GIF if the result is no larger. Max-duration safety stop
  (default 2 min) and spool-cap stop-and-save (500 MB cap, one
  warning event at 80%) finalize and save instead of discarding;
  display/source loss does the same when at least one frame was
  captured. Discard deletes spool + GIF. Auto-save names are
  `CropLoop_YYYYMMDD_HHMMSS.gif` (UTC) in the configured folder
  (default `Pictures/CropLoop/`), collision-suffixed.
  Settings (fps, quality, cursor, save folder, pause/stop hotkeys,
  ask-first) persist as hand-rolled JSON in the per-OS config dir;
  no new dependency. Leftover spools are scanned at startup and
  offered for recovery/discard, never silently deleted.
- **`src-tauri` app wiring**: Tauri starts with no window on
  Windows; the native frame thread forwards intents to a controller
  thread that owns the session, settings, frame handle and hotkey
  registration, so session state is touched from one thread.
  Frame region is converted to source-relative crop via the
  backend's monitor rect; moving the frame while recording updates
  the crop (size locked). The frame window is excluded from
  capture. Hotkeys (default Ctrl+Alt+Shift+P pause/resume,
  Ctrl+Alt+Shift+S stop, configurable) are registered with
  `RegisterHotKey` only while recording and unregistered on
  stop/cancel; a registration conflict is reported and recording
  continues. Single instance via named mutex: relaunching while
  recording posts a show message to the frame window (its toolbar
  is the stop UI) and the second process exits. Encode runs on a
  worker thread; progress/cancel/finished are events to the result
  window.
- **Result window** (lazy Tauri webview, label `result`, created
  on stop, destroyed on close): preview via the asset protocol
  with a runtime-granted file scope, dimensions/duration/size/
  dropped-frame count/quality, amber badge over 5 MiB and red
  over 10 MiB, Re-export smaller, prominent Delete (two-step
  confirm), Open folder, Copy file (Windows `CF_HDROP` file
  clipboard), Copy path (`CF_UNICODETEXT`), Record again, encode
  progress bar + cancel, cancelled state with Retry. Closing the
  result deletes the spool (the GIF remains). Settings window
  (label `main`, `--settings` or non-Windows) edits the persisted
  settings and lists recovery offers. Vanilla TypeScript, no
  framework, no external assets.

## Verification

- 70 engine tests pass locally (19 new in croploop-session:
  end-to-end synthetic → spool → GIF header/dimensions/duration,
  pause/resume timing, cancel-keeps-spool + retry,
  re-export smaller-or-equal, safety stop, spool-cap warn +
  stop-and-save, queue drop counting, discard, recovery scan,
  settings JSON round-trip, hotkey parsing, auto-save naming).
- `cargo run --release -p croploop-session --example smoke`:
  synthetic 320×180, 30 frames, 2.92 s, 18,517-byte GIF, 0 drops.
  Wired into the CI engine job as the M4 e2e smoke step.
- fmt + clippy (`-D warnings`) clean on Linux for all engine
  crates including session; clippy clean for frame + session on
  the Windows target; app crate `cargo check` clean for the
  Windows target. App clippy on the Windows target cannot run on
  the Linux VM (tauri-winres needs `llvm-rc`); CI's windows-app
  job is the check.
- Frontend `npm run build` passes.

## Dependencies added

- `serde` + `serde_json` (MIT OR Apache-2.0) in the app crate
  only, for Tauri command payloads; already transitive via Tauri.
- `windows` 0.58 (already used by frame/capture) in the app crate,
  target-gated, for hotkeys/clipboard/single-instance.
- Session crate: no new external dependencies.

## Unproven / limitations

- Result-window RAM ≤150 MB: not measured headless. Design
  reasoning: no webview exists until Stop, one small vanilla-TS
  page, preview is the GIF file itself; measurement needs a real
  Windows desktop session (beta checklist).
- Real-hardware behaviour: hotkey conflicts with other apps,
  clipboard paste into Explorer/browsers, relaunch-while-recording,
  frame/capture interaction at screen edges and across DPI
  changes, encode tail time on a mid-range laptop.
- Ask-first saving is a persisted setting only; the ask dialog is
  not implemented yet (auto-save always). Cursor/click overlay
  metadata is recorded in the spool but not composited yet.
- Non-Windows: settings/recovery/re-export compile and run;
  recording needs the macOS/Wayland/X11 frame + capture stages.
