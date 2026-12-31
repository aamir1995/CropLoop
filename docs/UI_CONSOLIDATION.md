# UI consolidation — single main window (post-beta.1 feedback)

> **Historical record (beta.1/beta.2).** This shell was replaced in
> 0.2.0-beta.3 by the dotted selection rectangle and floating
> toolbar; see [UI_BETA3.md](UI_BETA3.md). Kept for the design
> history and the data-integrity reasoning it records.

Real-hardware feedback on 0.2.0-beta.1: after saving, another window
showed only "loading…" and Record again; startup should be one welcome
prompt with "don't show again" instead of a separate help window; all
options should live in one main window; general UI/UX polish.

## Root cause of the "loading…" window

The exact interleaving on the test machine is not provable from here,
but the beta.1 code had three defects that each produce an empty or
stuck result window with little more than Record again / Close, and
the fix removes all three by construction:

1. **Terminal encode states existed only as one-shot events.**
   The shared snapshot carried `result` / `encoding` / progress, but
   *cancelled* and *failed* were only `encode-cancelled` /
   `session-error` events. `ensure_result_window` created the webview
   asynchronously and the event was emitted immediately after, before
   the fresh page had registered listeners — so it was lost. The new
   window then fetched a snapshot with `encoding=false, result=null`
   and had no way to know a take was waiting for Retry: an empty
   state with Record again and no recovery action. The ask-first
   save-dialog cancel path hit this deterministically (it created the
   window and emitted `encode-cancelled` in the same breath), as did
   a fast cancel/failure before the page loaded.
2. **Window create/destroy raced.** `ensure_*_window` checked
   existence synchronously but created asynchronously on the main
   thread, while destroy was also queued. A show that arrived while
   a destroy was pending found the doomed window, showed it, and
   queued no creation; the destroy then removed it and later events
   went nowhere. Conversely a stale window could be reshown with its
   old page state, because nothing re-ran its initial fetch. The
   `result_closing` flag was reset by ensure before a queued destroy
   ran, breaking close routing in the same window of time.
3. **A loading dead-end in the page itself.** The result view's
   initial state was literally `Loading…` with Record again always
   visible, and if the initial invoke never settled (or listener
   registration hung) nothing replaced it — no error, no retry, no
   timeout.

## Architecture now

- **One lazy Tauri window**, label `main` (the only label in
  `capabilities/default.json`; `tauri.conf.json` still declares no
  windows). It hosts six views: **welcome, recording (result),
  settings, help, diagnostics, recovery**, switched by a nav bar.
  There are no separate help/result/settings windows.
- **Lazy as before:** no webview exists in the frame-only idle path.
  The window is created on demand — first-run welcome, a recovery
  offer at startup, Stop (result view), the frame's settings button,
  `--settings`, or relaunch with `--settings` — and **destroyed on
  close, never hidden**, so idle RAM is unchanged in design.
- **Snapshot is the single source of truth.** `get_ui_state` and the
  `ui-state-changed` event carry the full `UiStateInfo`: requested
  view + `viewSeq`, monotonic `stateSeq` (stale payloads ignored),
  phase, `encodeStatus` (`idle|encoding|cancelled|failed|ready`),
  progress, result, `encodeError`, `canRetry`, settings, recovery
  offers, hotkey problem and recent errors. The controller publishes
  after every command. One-shot events (`encode-progress`,
  `encode-finished`, `encode-cancelled`, `session-error`) remain for
  compatibility but nothing depends on catching them.
- **Window operations are serialised:** show/destroy are always
  queued on the main thread in controller order (no synchronous
  existence check), the requested view is recorded in the snapshot
  before creation is queued, and `window_open` is tracked
  synchronously so quit decisions never depend on queued work.
- **Welcome:** first run opens the main window on a concise welcome
  view with a "Don't show this again" checkbox (ticked by default),
  persisted via `set_onboarding_seen` on toggle and on Get started;
  unticking shows it again next launch, and Settings has the inverse
  "Show the welcome screen when CropLoop starts" toggle. Get started
  returns to the frame (or settings/recovery when appropriate) and
  never quits. Full text lives in the Help view.
- **Closing semantics:** window X during encoding keeps the window
  on the progress view; with the frame alive it destroys only the
  webview and the take stays available on reopen (spool retained);
  with no frame left it quits instead of lingering invisibly.
  Done / Record again / Delete are the explicit discard paths
  (spool deleted, GIF kept for Done/Record again). Starting a
  recording closes the window if it showed the take/welcome, but
  leaves settings/help/diagnostics/recovery open so unsaved edits
  survive. The main window is also excluded from capture, like the
  frame.
- **No dead-ends:** initial load has a timeout that becomes an error
  with Try again; every view has a real empty state with next
  actions; cancelled/failed encodes show Retry (when a spool exists)
  and Delete; recording/paused phases explain the toolbar/hotkeys.
- **Polish:** consistent header/nav/panels, keyboard-accessible nav
  with `aria-current`, focus moved to the heading on
  backend-forced view changes, visible focus rings, `aria-live`
  status lines, grouped settings (Recording / Saving / Hotkeys /
  Startup), preset descriptions, and a size-expectation hint that
  warns for 15–20 fps and/or Sharp (e.g. 1920×1080 at 20 fps can
  reach tens of megabytes; 800×450 at 10 fps Balanced is the
  recommended sharing starting point). Vanilla TypeScript, no
  framework, no new dependencies. Preset names Small / Balanced /
  Sharp are unchanged; the descriptions are UI text only and assume
  Small = strongest compression/smallest file, Balanced = default
  balance, Sharp = maximum detail/largest file — if encoder tuning
  changes those trade-offs, update `qualityDescription` in
  `src/main.ts` and the Help "Keeping GIFs small" section.

Commands kept working: `app_version`, `get_result`,
`get_encode_state` (now also `status`/`error`/`canRetry`),
`reexport_smaller`, `retry_encode`, `cancel_encode`, `delete_take`,
`open_folder`, `copy_file`, `copy_path`, `record_again`,
`close_result`, `get_settings`, `save_settings`, `get_recovery`,
`recover_take`, `discard_recovery`, `get_diagnostics`,
`copy_diagnostics`, `mark_onboarding_seen`, `open_settings`.
Added: `get_ui_state`, `report_view`, `dismiss_welcome`,
`set_onboarding_seen`. The session crate is untouched
(`onboarding_seen` already existed); the encoder crate is untouched.

## Verification (local)

- `npm run build` passes (dist JS ~17.4 kB, smaller than beta.1).
- `cargo fmt -p croploop -- --check` clean.
- `cargo clippy -p croploop --all-targets --target
  x86_64-pc-windows-msvc -- -D warnings` clean, with the
  resource-compile step stubbed locally (`llvm-rc` absent on the VM;
  check/clippy only, CI does the real build). This also
  compile-checks the new app unit tests.
- New unit tests cover the guard logic: retry derivation
  (cancelled/failed + spool + no result), startup-view laziness
  (welcome / recovery / settings / no window), close-action
  decisions, and view/status serialisation. They cannot execute on
  this VM (Linux app build needs GTK; Windows target is cross), so
  execution is a CI/real-hardware item.
- `cargo test -p croploop-session` passes (23 tests) as a
  regression check; no engine crate was modified.

## Unproven / limitations (real Windows)

- The whole window lifecycle on real Windows: first-run welcome
  beside the frame, Stop opening the result view, X/close/quit
  paths, relaunch `--settings`, frame-close with the window open,
  main-window capture exclusion, and webview RAM with the single
  window open (budget unchanged in design, still unmeasured).
- Preview after Re-export smaller replaces the same file path; the
  preview URL is unchanged, so a cached image could in principle be
  shown until reopen. Not changed here to avoid risking the asset
  protocol path; verify on hardware.
- The exact beta.1 interleaving (which of the three defects fired)
  remains unproven; all three are fixed and the cancelled/failed
  states are now renderable from snapshot state alone.
