# Spike results

Throwaway probes that answer one risky question each, run in CI
(GitHub Actions). Plan and budgets: [PLAN.md](PLAN.md).
Last updated 2026-12-30.

## Spike 1 — native frame click-through (Windows/macOS)

**Verdict: pass on both platforms, as far as CI can prove.**

Question: can a native-drawn frame be click-through in its interior
while its border and toolbar stay interactive, within the idle-memory
budget (≤60 MB, no webview)?

- Windows: frame shaped with `SetWindowRgn` (border + toolbar only;
  the interior is not part of the window). 100/100 scripted interior
  clicks (including fast-entry teleport + immediate click) reached the
  target window underneath, 0 dropped; border 10/10 and toolbar 10/10
  reached the frame. Memory 1.62 MB private bytes.
- macOS: four native border windows + toolbar, synchronised. 100/100
  interior clicks delivered to the target via real `CGEvent` posting
  (not just hit-test geometry); border 10/10, toolbar 10/10. Memory
  11.10 MB `phys_footprint`. (Peak RSS was ~65 MB, but that counts
  shared framework pages; `phys_footprint` is the figure comparable to
  Windows private bytes, and the budget is judged on it.)

Runs: [first](https://github.com/aamir1995/CropLoop/actions/runs/52597992527),
[passing](https://github.com/aamir1995/CropLoop/actions/runs/52600532848).
Probe: `spikes/spike1-frame`.

Not proven by CI (needs real displays / beta testers): multi-monitor
behaviour, per-monitor DPI changes, drag/resize tearing, four-window
sync while dragging on macOS, Retina scaling.

## Spike 2 — Wayland portal surface (GNOME/KDE)

**Verdict: answered as far as headless CI can; the plan's assumptions
hold.**

Question: do current GNOME/KDE expose the portal surface the Wayland
design needs (host Registry identity, ScreenCast, GlobalShortcuts),
and what does the Ubuntu 24.04 fallback look like?

Headless GNOME/KDE sessions in CI, four jobs: Fedora 45 (current)
GNOME + KDE, Ubuntu 24.04 GNOME + KDE (fallback).

| | Fedora GNOME | Fedora KDE | Ubuntu 24.04 GNOME | Ubuntu 24.04 KDE |
|---|---|---|---|---|
| Registry.Register | accepted | accepted | absent | absent |
| ScreenCast | v5 | v6 | v5 | v5 |
| GlobalShortcuts | v2 | v2 | absent | v1 |
| CreateSession + SelectSources | ok | ok | ok | ok |
| Start | consent dialog (timeout) | consent dialog (timeout) | consent dialog (timeout) | cancelled, no streams |
| BindShortcuts | first-bind dialog (timeout) | first-bind dialog (timeout) | n/a | responded, **unbound** |

Findings that shape the product:

- Current GNOME/KDE accept the reverse-DNS app identity
  (`io.github.croploop.CropLoop`) via the host Registry, and provide
  ScreenCast + GlobalShortcuts as the plan assumes.
- Ubuntu 24.04 GNOME is exactly the expected fallback: ScreenCast
  only, no Registry, no GlobalShortcuts. The "shortcuts unavailable"
  fallback UI and a non-shortcut stop control are genuinely required
  there. Ubuntu KDE does have GlobalShortcuts (v1).
- BindShortcuts can succeed while leaving shortcuts **unbound** (no
  key assigned), as on Ubuntu KDE. An unbound shortcut is not a stop
  control: the app must check the returned trigger descriptions and
  never hide its window without a verified way to stop recording.
- Start/BindShortcuts reaching the consent/first-bind dialog stage in
  headless CI (timeouts with nobody to click) is expected behaviour,
  not a failure.

Runs: [portal surface](https://github.com/aamir1995/CropLoop/actions/runs/52606904705),
[session flow](https://github.com/aamir1995/CropLoop/actions/runs/52611034160).
Probe: `spikes/spike2-wayland`.

Not proven by CI (needs real desktops): consent-dialog UX, consuming
PipeWire frames, still-frame region selection/crop, restore tokens,
sharing-indicator stop, launcher relaunch restoring a Stop window,
NVIDIA + Wayland.

## Spike 3 — native capture (Windows/macOS)

**Verdict: proven in CI on both platforms.**

Question: can native capture (Windows Graphics Capture /
ScreenCaptureKit) deliver frames we can crop dynamically, with
cursor/border control and own-window exclusion?

- Windows: WGC delivered frames at 1024×768 with monotonic
  timestamps; a moving 800×450 crop averaged 312 µs; cursor capture
  and the capture-border requirement could both be switched off, and
  own-window exclusion (exclude-from-capture affinity) worked.
- macOS: ScreenCaptureKit captured 51 frames at 1920×1080, 15 fps,
  first frame in 343 ms, with no permission block on the runner.
  (An earlier probe segfaulted; the fix retained completion-handler
  objects inside the handlers and added stage checkpoints so a crash
  still leaves partial findings.)

Runs: [Windows](https://github.com/aamir1995/CropLoop/actions/runs/52629581094),
[macOS](https://github.com/aamir1995/CropLoop/actions/runs/52633333347).
Probe: `spikes/spike3-capture`.

Not proven by CI (needs real hardware): consent-dialog UX, HDR
(CI displays are SDR), whether capture-border removal works for an
unpackaged app (consent was not requested in CI), DPI changes and
display disconnect mid-recording.

## Spike 4 — encoder + spool

**Verdict: dirty-rect/UI encoder approved (2026-12-30)
as the sole automatic encoder; spool and timing pass by wide
margins.**

Question: gifski vs a dirty-rectangle/UI encoder (shared palette, no
dithering, sub-rectangle diffs) on terminal typing, docs scrolling
and smooth animation; plus spool format/size, crash recovery and
timestamp quantization. Synthetic clips, 800×450; benchmark run
locally and reproduced in CI (terminal 27.9 KiB, docs 1,365.7 KiB,
smooth 6,300.7 KiB — matching local numbers).

- Terminal: dirty-rect 28 KiB vs gifski 68 KiB at default quality,
  and ~5× faster in prototype form. No dither noise around text.
- Docs scrolling: dirty-rect 1,370 KiB, within 6% of the best gifski
  setting, with better SSIM than gifski at comparable size.
- Smooth animation: dirty-rect 6,301 KiB vs gifski 14,251 KiB at
  default quality — gifski spends bits on per-frame palettes and
  dithering. Caveat: the synthetic gradient is smoother than real
  video; gifski's advantage on photographic content is the one claim
  this spike could not test.
- Spool: changed-rect chunks with timestamps, keyframe every 100
  frames, length+CRC framing. Worst format 181 KiB for a 30 s UI
  clip vs the 50 MB budget. Recommended format QOI + compression.
  Truncating the spool mid-chunk recovered to the last complete
  chunk every time; a crash loses at most the last partial chunk.
  Re-export from spool reproduces identical GIF bytes.
- Timing: 11/11 tests pass, including actual-timestamp quantization,
  static gaps carried by the stop clock, the hold-newest frame-rate
  limiter, and 0 ms total duration error over a simulated 2 minutes
  with drops, jitter and static gaps.

Run: [CI benchmark](https://github.com/aamir1995/CropLoop/actions/runs/52633186626).
Probe: `spikes/spike4-encoder`.

Not proven: established tools were not measured (they cannot run in CI),
so the "no larger than established tools on UI clips" gate is still open;
clips were synthetic, so real-capture sizes will be larger for every
encoder and the smooth-content ranking may change. The encoder stays
behind an interface so gifski can be revisited if real content shows
it winning at equal readability.

## Remaining spikes

- Spike 5 — packaging. Skipped in full by decision
  (2026-12-30): the approved dirty-rect encoder removes the
  gifski/libimagequant CI-build question Spike 5 was partly scoped
  to answer, and AppImage vs Flatpak cannot be judged without the
  real Linux binary. The tag → draft-release pipeline is folded into
  the Windows beta as its first milestone instead. See
  [WINDOWS_BETA_PLAN.md](WINDOWS_BETA_PLAN.md).
