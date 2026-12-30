# M5 — Beta hardening: budget audit, agent-mode audit, release gate

Milestone M5 of [WINDOWS_BETA_PLAN.md](WINDOWS_BETA_PLAN.md):
onboarding, diagnostics, beta docs, budget audit, and preparation
of the first public beta (**0.2.0-beta.1**, Windows only). This
document is the audit record. Tester-facing material is in
[BETA.md](BETA.md); release notes in [../CHANGELOG.md](../CHANGELOG.md).

Nothing here publishes anything: the draft release is created by CI
and published manually after review (steps at the end).

## What M5 added

- **First-run onboarding**: welcome/help section in the settings
  window (how to record, hotkeys, where GIFs save, privacy:
  local-only, no telemetry, Windows capture-border explanation,
  primary-monitor note). Shown automatically on first run — the
  settings window opens once beside the frame — persisted via
  `onboarding_seen` in settings, reopenable any time via
  Help / getting started, Settings & help in the result window, or
  relaunching with `--settings` while running.
- **Diagnostics**: Copy diagnostics in Settings produces plain text
  (version, OS/Windows build from the registry, capture backend,
  source summary, border status, settings summary, save folder,
  state, last result, hotkey problem, recent errors). Shown in the
  window for review and copied to the clipboard. Local only;
  nothing is sent. User-visible errors are now also recorded in a
  capped recent-errors list and surfaced in the settings window,
  not only the result window/log.
- **Ask-first saving implemented**: the persisted setting now opens
  a native Windows save dialog after Stop (comdlg32 via the existing
  `windows` crate; no new dependency, no dialog plugin). Cancelling
  keeps the spool and offers Retry (which asks again) or Delete.
  Retry and recovery encodes ask too; re-export smaller does not
  (same file). Non-Windows falls back to auto-save with a log line
  until those stages land.
- **Settings validation**: `Settings::validate()` in the session
  crate (shared by future front-ends) rejects unsupported fps,
  unparseable or identical hotkeys, and relative save folders; an
  uncreatable save folder fails at save time with a clear message
  instead of at encode time. Settings JSON carries `"version": 1`
  and saves atomically (temp + rename).
- **Static-tail timing fix** (audit finding): backend timestamps
  only advance when frames arrive, so on a static screen the stop
  clock truncated the tail and the 2-minute safety stop could not
  fire. Presentation time is now the max of backend-pts time and
  pause-excluded wall-clock time; safety stop is enforced on
  static ticks. Covered by a synthetic static-backend test.
- **Recovery path validation**: recover/discard commands only act
  on `.clsp` files inside the spool cache dir (canonicalised), so
  the webview cannot encode/delete arbitrary paths.
- **Docs**: [BETA.md](BETA.md) (install, SmartScreen walkthrough,
  known limitations, bug reporting, real-hardware tester
  checklist), [CHANGELOG.md](../CHANGELOG.md),
  [CONTRIBUTING.md](../CONTRIBUTING.md) (DCO, build/test),
  GitHub issue templates (bug + feature, the latter asking
  human/agent), README status/download update.
- **Version 0.2.0-beta.1** in the Cargo workspace, `tauri.conf.json`,
  `package.json`/lockfile and `Cargo.lock`. Semver-valid everywhere;
  the release workflow copy (`ci/release.yml`) defaults to tag
  `v0.2.0-beta.1` and marks hyphenated tags as prereleases. The
  draft-release build is the proof that the NSIS bundler accepts a
  prerelease version; if it does not, fall back to `0.2.0` with beta
  labelling in docs/release notes only (do not publish a mislabelled
  installer to find out — check the draft first).

## Budget audit (PLAN.md §4)

Status key: **measured** = number from CI/local run;
**pass/fail** = CI enforces the threshold by exit code but the exact
figure was not extracted; **estimated** = design reasoning only;
**unmeasured** = needs real hardware/beta; **n/a yet** = later stage.

| Budget | Status | Evidence | Gap / next measurement |
| --- | --- | --- | --- |
| Idle RAM, frame shown, no webview ≤ 60 MB | pass/fail in CI; spike measured | Spike 1 probe: 1.62 MB working set on Windows CI. M2 frame self-test enforces ≤ 60 MB by exit code in every CI run (exact figure not extracted). No webview exists until settings/result opens; first-run welcome is the one deliberate exception, destroyed on close. | Real-desktop figure from beta testers (BETA checklist). |
| Idle RAM, background, no window ≤ 30 MB | estimated | No background/no-window mode ships in the beta: the frame is the idle surface, closing it quits. The budget applies to a future tray/background mode. | Measure when/if background mode exists; do not claim now. |
| RAM with settings/result webview ≤ 150 MB | unmeasured | Design: lazy webview, destroyed on close, one small vanilla-TS page (dist JS ~28.6 kB), preview is the GIF file. Headless CI cannot measure a real webview session. | Beta checklist asks testers for Task Manager figures with result window open. Gates 1.0, not beta. |
| Installer Windows ≤ 20 MB | measured (placeholder), re-measure at draft | v0.1.0 draft proof: 1,848,462 bytes (1.76 MB) including NSIS overhead, placeholder shell. M5 app is larger (session/result/diagnostics) but the same order of magnitude; release workflow fails the build over 20 MB. | Read the size from the 0.2.0-beta.1 draft release summary before publishing. |
| Installer macOS DMG ≤ 25 MB / Linux .deb,.rpm ≤ 20 MB / AppImage,Flatpak ≤ 150 MB | n/a yet | No macOS/Linux builds in this beta. | Audit at those stages. |
| Cold start to frame ≤ 1 s | pass/fail in CI | M2 frame self-test enforces ≤ 1 s by exit code in CI (exact figure not extracted). First run also opens the settings/welcome window, which is not the frame path. | Real-hardware feel from beta. |
| Recording CPU 800×450 @ 10 fps ≤ 50% one core | unmeasured | Crop is GPU-side with CPU row copy (M3; capture self-test enforces crop avg < 5 ms in CI, exact figure not extracted). Whole-pipeline CPU on a mid-range laptop is not measured. | Beta checklist CPU item; gates 1.0. |
| Click-through 0/100 dropped, incl. fast entry | measured in CI | Spike 1: 100/100 interior clicks on Windows (and macOS probe). M2 self-test repeats 100 interior (incl. fast-entry) + border/toolbar against the product frame in CI. | Drag/resize tearing across DPI/multi-monitor unproven — beta checklist. |
| Encoder UI clips ≤ established tools, SSIM no worse −0.005 | partially measured; comparison open | Synthetic clips (M1, CI): terminal 28.2 KiB, docs 1,321.5 KiB; encoder beat the benchmarked alternative on all synthetic clips in Spike 4. Established-tool size/SSIM on real UI clips was never measured — the one Spike 4 gate still open. SSIM not re-measured for the Rust port. | Real-clip comparison during beta; do not claim superiority in release notes. |
| Encoder smooth clip ≤ 120% of best candidate | measured on synthetic clip | Smooth clip 6,514.3 KiB (M1 CI), well under the Spike 4 alternative (14,251 KiB prototype comparison). Synthetic content only. | Real smooth content in beta feedback. |
| Spool 800×450 UI 30 s ≤ 50 MB; cap 500 MB | measured (synthetic), cap enforced | Terminal-clip spool ~79.5 KiB (M1 local). Cap + 80% warning + stop-and-save implemented and tested (M4). | Busy real-desktop spool growth from beta. |
| Stop tail encode 800×450@10fps ≤ 10 s (30 s clip), ≤ 45 s (2 min) | measured-pass 30 s synthetic; 2 min estimated | M1 CI encode: terminal 0.42 s, docs 0.70 s (local VM 1.29/0.87 s); smooth 10 s@15 fps 1.60 s CI. 2 min is linear extrapolation only; the encoder collects all frames in RAM before writing (peak encode RAM unmeasured, ~1,200 frames at 2 min). Progress + cancel + spool retention implemented and tested. | Synthetic 2-minute + 1280×720@15 encode benchmark; beta long-recording checklist item. |
| Timing error ≤ 10 ms over 2 min | measured simulated; real capture unmeasured | Spike 4: 0 ms over simulated 2 min with drops/jitter/static gaps, 11/11 tests, ported to core timing; session pause/resume/drop tests. M5 fixed the static-tail stop clock (wall-clock presentation). | Real WGC cadence incl. long static stretches and display disconnect in beta. |

No budget was revised in M5. Unmeasured items are explicitly listed
as known limitations in BETA.md rather than claimed.

## Agent-mode assumption audit

Vision (2026-12-30): one product for humans and AI agents, agent
mode (CLI + MCP + headless, consent/audit) after this beta, sharing
the recording core. M5 audited the beta for human-only assumptions
that would block that, fixed the cheap ones, and documents the rest.

### Fixed in M5 (cheap, core-level)

- **Explicit output path**: `SessionConfig.output_path` +
  `RecordSession::set_output_path`. Output naming is no longer
  hard-wired to auto-save; the ask-first dialog uses it today, an
  agent front-end will set it directly. Tested end to end.
- **Machine-readable errors**: `SessionError::code()` gives stable
  codes (`capture_error`, `spool_error`, …) alongside human text.
  Append-only once shipped.
- **Machine-readable take metadata**: `TakeResult::metadata_json()`
  (dimensions, duration, frames, drops, size, quality, fps, region,
  stop reason, paths) so a non-GUI front-end reports a take without
  scraping UI strings. `TakeResult` now also carries fps, region
  and stop reason (`user`/`safety_stop`/`spool_cap`/`source_lost`)
  as provenance. Writing a JSON sidecar file is deliberately left
  to agent mode (naming/consent decisions belong there).
- **Diagnostics as data**: backend name, border status, source
  summary and recent errors are captured in the app snapshot, not
  only logged — the same fields an agent/status command will need.
- **Settings survive front-ends**: settings live in the session
  crate with tolerant JSON parsing; onboarding state cannot be
  reset by a settings save from another surface.

### Documented for agent mode (not built in M5)

- **Consent/indicator/audit**: no session identity, recording
  indicator policy, human-granted permission, or audit log yet.
  The human frame is the indicator today. Agent mode must design
  this before any autonomous recording; Wayland portal consent and
  the never-hide-without-stop-control rule already constrain it.
- **No CLI/MCP/IPC surface, no console**: the release binary is a
  Windows GUI-subsystem app; unknown args are ignored, there are no
  exit codes, and the single-instance mutex silently absorbs later
  launches (shows the frame / opens settings). Agent mode needs a
  console entry point (separate binary or attach) sharing the
  session crate, argument parsing before GUI/single-instance
  logic, JSON on stdout, and an ownership model vs a running GUI
  instance (bypass with arbitration, or IPC) so a CLI call is never
  silently swallowed. A second process cannot yet ask for status
  or stop a take; relaunch-as-stop-UI is the human version.
- **Region/monitor identity is implicit**: `Region` carries no
  monitor id, scale, or coordinate-space tag; the app converts
  screen-space to source-relative crop after backend start, the
  backend captures the primary monitor only, and monitor rect is
  not on the `CaptureBackend` trait. Agent mode needs numeric
  region + monitor enumeration/selection and documented coordinate
  spaces at every API boundary (the crop mechanism already
  supports it). Out-of-source regions currently drop frames until
  Stop rather than failing preflight.
- **Single session, single instance, pull-driven API**: one take
  at a time; `pump()` must be looped by the caller, encode blocks
  with a progress closure, and the controller-thread pattern that
  owns the session is app-private. Agent mode should lift that
  pattern into a reusable facade (start with region/duration/
  output → handle, status/stop/cancel). Spool lifetime is also a
  UI policy today (deleted on result close); agent mode needs an
  explicit retention option.
- **Errors at the app layer are strings**: Tauri commands return
  `Result<_, String>`; session codes exist underneath but are not
  yet threaded through every app error. Do this when the CLI/MCP
  error contract is designed, once, rather than piecemeal.
- **Ask-first is a human dialog**: correct for the GUI; agent mode
  must never block on a dialog — explicit output path (above) is
  the agent equivalent, and ask-first must be ignored/overridden
  there by design.
- **Windows-only capture**: agent mode initially inherits the
  Windows backend + synthetic backend; headless CI recording can
  use the synthetic source, real headless desktops wait for the
  macOS/Wayland stages.
- **No metadata sidecar / contact sheet**: agents inspecting their
  own recordings (keyframes as images) is agent-mode scope.

## Verification (M5, local)

- `cargo fmt --all --check` clean.
- Clippy `-D warnings` clean: all engine crates on Linux;
  frame + session on `x86_64-pc-windows-msvc`; app crate on the
  Windows target (resource-compile step stubbed locally because
  `llvm-rc` is absent on the VM — check/clippy only, CI does the
  real build).
- Engine tests: 74 pass (4 new: explicit output path, error
  codes + metadata JSON, static-tail/safety wall clock, settings
  validation). Session smoke example still
  produces the 320×180 / 30-frame / 18,517-byte GIF, 0 drops.
- Frontend `npm run build` passes.
- No new external dependencies. `windows` crate features added:
  `Win32_UI_Controls_Dialogs`, `Win32_System_Registry`.
- Compile-verified only (needs real Windows): save dialog,
  registry OS version, clipboard diagnostics copy, first-run
  window opening, `--settings` relaunch handoff.

## Publish steps remaining (manual publish step)

M5 does not publish. To ship the beta, in order:

1. Push M5 files (single-commit snapshot). Browser-copy
   `ci/release.yml` changes (default tag `v0.2.0-beta.1`,
   prerelease flag) to `.github/workflows/release.yml` and verify
   the committed contents match the `ci/` copy.
2. Confirm CI green on the pushed commit (engine, frontend,
   windows-app incl. frame/capture self-tests).
3. Trigger the release workflow (`workflow_dispatch` with
   `v0.2.0-beta.1`, or tag `v0.2.0-beta.1`) to create the **draft**
   release. Check: installer name/version (prerelease version
   accepted by NSIS bundler), installer size ≤ 20 MB in the run
   summary, `SHA256SUMS` present and matching.
4. Review the draft, paste release notes (CHANGELOG
   0.2.0-beta.1 + known-limitations link to BETA.md), confirms it is
   marked prerelease, and publishes. The old v0.1.0 draft stays
   unpublished (or delete it).
5. Post the beta-tester call pointing at BETA.md's checklist;
   feedback via GitHub issues (templates in place).
6. PR workflow with automated review and CI tests on every PR is
   in force from the refinement round (no direct pushes to `main`);
   agent mode is the next stage before macOS.
