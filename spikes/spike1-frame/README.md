# Spike 1 — Native frame click-through probe

Throwaway probe for CropLoop plan v4 §11 Spike 1 / §5 shell architecture.
It answers one question: **can a native-drawn capture frame (border +
toolbar) sit over another app while clicks through its interior reach the
app underneath, within the idle-memory budget?**

## What it does

Both platforms create a click-counting "target" window (the app being
recorded) and overlay the frame, then synthesize real clicks:

- **Windows** (`src/windows_probe.rs`): one frame window shaped with
  `SetWindowRgn` — outer rect minus the interior hole, so the interior is
  not part of the window at all. Clicks are injected with `SendInput`.
  `HTTRANSPARENT` is deliberately not used (same-thread only, plan §5).
- **macOS** (`src/macos_probe.rs`): four border windows + one toolbar
  window at floating level; nothing covers the interior. Clicks are
  injected with `CGEvent` posting and counted via a local `NSEvent`
  monitor keyed by window number. If event posting is permission-blocked
  (no Accessibility grant — likely on CI runners) and zero events arrive,
  the probe falls back to `windowNumberAtPoint` hit testing and reports
  `"method": "hit_test_fallback"`. That proves window geometry, **not**
  end-to-end click delivery, and must be read as weaker evidence.

Click sequence (both platforms): 100 interior clicks on a 10×10 grid —
50 normal, 50 "fast entry" (cursor teleports from outside the frame and
clicks in the same input batch with no settle time, per plan §4 so a
cursor-polling design cannot pass trivially) — then 10 border clicks and
10 toolbar clicks. Window-at-point hit tests for interior/border/toolbar
are recorded as diagnostics. Memory is process private bytes on Windows
(`GetProcessMemoryInfo` `PrivateUsage`) and peak RSS on macOS
(`ru_maxrss`).

Output is a single JSON object on stdout and, with `--out <path>`, to a
file. Exit code 0 = pass, 1 = fail, 2 = unsupported platform (Linux).

## Pass criteria (plan §4, the part CI can prove)

- **0 dropped clicks in 100** interior clicks (all received by target).
- Border and toolbar clicks all received by the frame.
- Memory **≤ 60 MB** (idle frame budget; the probe has no webview, like
  the planned idle state).
- On macOS, a `hit_test_fallback` pass counts as *geometry proven, click
  delivery unproven* — closing that gap needs a real Mac session or beta
  testers, per plan §11.

## How to run

Locally (Windows/macOS):

```sh
cargo run --release -- --out spike1-result.json
```

On Linux the crate builds and runs but only reports `unsupported`
(exit 2); that path exists so the report shape can be sanity-checked.

In CI: `ci/spike1.yml` runs the probe on `windows-latest` and
`macos-latest`, uploads `spike1-result.json` as an artifact even on
failure, and caps the job at 15 minutes (probe step 3 minutes) so a hung
GUI cannot burn the job. The parent places it at
`.github/workflows/spike1.yml`; it assumes the probe is at
`spikes/spike1-frame/` in the repo.

## Known CI limitations (unproven by this spike)

- Runner desktops are headless/virtual (Windows ~1024×768, no physical
  monitor): **border tearing on drag/resize across DPI** (plan §4) is not
  exercised at all — the probe never moves the frame.
- macOS click *delivery* may be unprovable in CI (event-posting
  permission); see the fallback note above. Four-window synchronization
  during drag/resize is likewise untested here.
- Windows `SendInput` can be blocked in non-interactive sessions; the
  JSON notes flag `SendInput inserted 0 events` if so, and the
  hit-test diagnostics still show whether the region geometry is right.
- Memory numbers are for a bare probe process, not the real app shell;
  they validate the "no webview at idle" premise, not the final binary.
- Real-display behaviour (multi-monitor, per-monitor DPI, Retina
  scaling, NVIDIA) remains for beta testers / rented machines (plan §11).
