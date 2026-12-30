# Spike 3 — native capture

Throwaway probe. Plan: [../../docs/PLAN.md](../../docs/PLAN.md) §6.

## Question

Can the native capture backends deliver frames we can dynamically
crop, at acceptable CPU cost, with the controls the product needs?

- **Windows** (Windows Graphics Capture): capture item for the primary
  monitor, frame pool/session, ~3 s of frames, frame size/format,
  timestamp monotonicity, moving 800×450 CPU crop cost, cursor-capture
  toggle (the Windows 10 2004 floor), yellow-border property
  presence/setability (build 20348+), own-window exclusion via
  `WDA_EXCLUDEFROMCAPTURE`, DXGI output colour space / bits per colour
  (HDR signal).
- **macOS** (ScreenCaptureKit, `objc2-screen-capture-kit`):
  screen-recording permission preflight, shareable content
  (displays/windows/applications or the exact error), and if allowed a
  ~3 s stream of the main display with frame count, pixel format,
  timestamp monotonicity and moving 800×450 CPU crop cost.
  Own-window exclusion is via `SCContentFilter` excludingWindows.
  If preflight is false the probe reports `blocked_by_environment`
  without calling `getShareableContent` (the first CI run segfaulted
  with no result JSON; completion-handler objects are now retained
  inside the handler before crossing threads, and stage checkpoints
  write partial JSON + flushed stderr markers before each risky call
  so any future crash localises itself via `last_stage`).

## Method / report shape

Findings are data (Spike 2 model). The probe prints one JSON report
(and writes `--out <path>`), with `platform`, `method`, `verdict`,
a `findings` object, `errors` (verbatim API errors) and `notes`.
Verdicts: `proven` (frames captured and cropped),
`blocked_by_environment` (API present, environment said no — no
permission, headless session, consent dialog), `failed` (API
absent/broken), `unsupported` (not Windows/macOS). Exit 0 when
detection completed (`proven` or `blocked_by_environment`), 1 on
`failed`, 2 on `unsupported`. Hard internal timeouts everywhere;
the probe never hangs and never triggers a consent/permission prompt.

## Pass criteria (what CI can prove)

- Windows: WGC supported, capture item created, session starts,
  cursor toggle settable, border property state known, own-window
  affinity accepted; frames + crop timing if the CI desktop
  composites.
- macOS: permission state and shareable-content outcome known
  exactly; frames + crop timing if permission is granted in CI
  (not expected).

## What CI cannot prove

- Real consent UX: Windows border-removal consent
  (`GraphicsCaptureAccess`, package capability, unpackaged
  feasibility) and macOS permission grant/relaunch/re-confirmation.
- HDR tone handling, protected-content black frames, per-monitor DPI
  changes and display disconnect mid-recording, screen-edge regions
  (border entering the crop), Retina logical-vs-pixel sizing in
  practice, capture CPU under a real moving desktop.
- Those need real hardware / beta testers, as with Spikes 1–2.

## Run

CI: `ci/spike3.yml` (parent copies to `.github/workflows/spike3.yml`),
windows-latest + macos-latest, JSON artifact uploaded always.
Locally on Linux it prints the `unsupported` JSON and exits 2;
`cargo check --target x86_64-pc-windows-msvc` and
`--target aarch64-apple-darwin` verify the platform code compiles.
