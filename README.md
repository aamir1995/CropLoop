# CropLoop

**Tiny, frame-first, direct-to-GIF screen recorder for Windows, macOS and Linux.**

Drag a dotted rectangle over what you want to show, press record on
the small floating toolbar, get a small, sharp GIF. No account, no
watermark, no upload, no video formats — GIF only, done well.

CropLoop is a free and open-source (AGPL-3.0-or-later) tool for everyone: developers and technical writers making GIFs
for READMEs, documentation and bug reports, and anyone who wants
to show, not tell — a quick how-to for a colleague, a bug clip for
support, a moment worth sharing. AI agents are first-class users
too: agent mode (CLI/MCP, on the user's machine or headless) is
planned on the same recording core, with consent and audit
controls — see Platform support below.

> **Status: Windows beta, 0.2.0-beta.6.** Windows only for now
> (Windows 10 version 2004+ / 11); macOS and Linux are later stages,
> and agent mode (CLI/MCP, headless) is planned for a later stage.
> Beta.6 keeps the dotted selection rectangle and compact
> floating toolbar, makes encoding toolbar-only with a compact
> result card, and reworks Small / Make smaller around a
> readable-quality floor (see [docs/UI_BETA6.md](docs/UI_BETA6.md)). Spikes 1–4 are done (see
> [docs/SPIKE_RESULTS.md](docs/SPIKE_RESULTS.md)) and the Windows beta
> was built milestone by milestone (see
> [docs/WINDOWS_BETA_PLAN.md](docs/WINDOWS_BETA_PLAN.md)).

## Download

The beta installer will be published on the project's **GitHub
Releases** page — check there for `0.2.0-beta.6`, and download only
from that page. The beta installer is **unsigned**, so Windows
SmartScreen will warn on first run; verify the download against the
release's `SHA256SUMS` file first. Install instructions, the
SmartScreen walkthrough, known limitations and the tester checklist
are in [docs/BETA.md](docs/BETA.md). Changes are listed in
[CHANGELOG.md](CHANGELOG.md).

## Highlights

- **Dotted selection rectangle, no main window.** Launch goes
  straight to capture setup: drag to select an area on the dimmed
  desktop, or adjust the restored previous region with its corner
  and edge handles. The rectangle is always on top with a
  click-through interior, so the recorded app stays usable, and it
  shows a live size readout (for example `1280 × 720`).
- **One small floating toolbar** holds everything during capture:
  capture mode, resolution preset, Record, frame rate, quality,
  cursor toggle, a gear for rare settings, and close. It is
  draggable — including across monitors, clamped fully inside
  the work area of whichever monitor its centre is over
  (on a monitor narrower than the toolbar, its controls
  shrink to fit so every control stays reachable; the M key
  also cycles the capture mode) — and
  remembers its single last position (not one per monitor). It
  morphs in place while recording, paused and encoding.
  Settings, help, diagnostics and recovery live in a panel expanding from the toolbar; the result is a small
  card with preview, facts and actions (Copy, Open folder,
  Smaller, Record again, Delete, Done). Done and Record again
  keep the saved GIF and discard the temporary recording;
  Delete removes the GIF; merely closing the card keeps the
  take available from the expanded panel.
- **Region, Window and Full screen modes.** Region is the
  drag-selected rectangle; Window snaps the rectangle to a chosen
  window (still adjustable; recording follows the region, so the
  rectangle stays put if the window moves); Full screen covers the
  whole monitor, with a large-file warning in the toolbar before
  Record. A delayed start (Off / 3 s / 5 s) counts down on the
  rectangle and toolbar, and Esc cancels it.
- **Live seconds, always visible.** While recording, an
  elapsed-seconds tag sits on the rectangle corner and the same
  clock runs in the toolbar, updating every second, with an
  approximate size-range estimate alongside. Paused time is excluded and
  shown frozen. Record / pause / resume / stop, the rectangle
  movable while recording, adjustable frame rate
  (5/10/12/15/20/24/30 fps, default 10), and recording-only hotkeys
  (Ctrl+Alt+Shift+P pause/resume, Ctrl+Alt+Shift+S stop).
- Resolution presets (640×360 to 1920×1080 plus custom numeric
  entry) and Small / Balanced / Sharp quality presets carry their
  warnings in the menu itself: large regions warn about file size,
  and Small warns it is full size but less smooth. No need to
  classify your content; the encoder choice is automatic, and the
  encoder is rebalanced for small files at crisp quality.
- Cursor shown or hidden. Click highlights (ring at the click
  point in the GIF) are on by default; toggle in gear settings.
- Auto-save to `Pictures/CropLoop/` by default. Make a smaller
  copy without re-recording (same dimensions, or half dimensions
  labelled as such; the original is always kept), from a capped
  local spool with crash recovery. Encoding progress lives on
  the toolbar only; the compact result card appears when ready. First run shows a one-time prompt above the toolbar,
  with a don't-show-again option and no settings in it.
- Local-only: no telemetry, no account, no network use.

## Platform support

| Platform | Minimum | Status |
| --- | --- | --- |
| Windows | 10 version 2004 / 11 | **Beta 0.2.0-beta.6** — dotted rectangle + floating toolbar (Region / Window / Full screen), Windows Graphics Capture, primary monitor |
| macOS | 13+ (Apple Silicon) | Planned — same rectangle and toolbar in the platform's design language, ScreenCaptureKit; Screen Recording permission required |
| Linux Wayland | GNOME / KDE | Planned — xdg-desktop-portal + PipeWire, region selected on a still frame (floating rectangles are not possible there), then the same toolbar; global shortcuts need GNOME 48+ / portal 1.20+, with fallbacks on older desktops |
| Linux X11 | Cinnamon-class desktops | Planned — floating dotted rectangle and toolbar, after Wayland |
| AI agents (CLI/MCP) | Same OS support as above | Planned next stage — CLI + MCP server over the shared core, headless or on the user's machine, with consent, recording indicator and audit log |

Delivery is staged: Windows beta → agent mode (CLI/MCP, headless,
for AI agents recording on the user's machine or headless, sharing
the same recording core) → macOS beta → Wayland beta → X11 → 1.0.
See [docs/PLAN.md](docs/PLAN.md) for scope, budgets, architecture
and the spike plan, and [docs/BETA.md](docs/BETA.md) for this beta's
known limitations.

## Spikes

Throwaway probes that answer one risky question each, run in CI:

- `spikes/spike1-frame` — native frame click-through on Windows/macOS.
  **Passed** in CI on both platforms.
- `spikes/spike2-wayland` — Wayland portal/shortcut surface on headless
  GNOME/KDE. **Answered** as far as headless CI can; plan assumptions
  hold, Ubuntu 24.04 fallback confirmed.
- `spikes/spike3-capture` — native capture (WGC / ScreenCaptureKit).
  **Proven** in CI on both platforms.
- `spikes/spike4-encoder` — encoder + spool benchmark. Dirty-rect/UI
  encoder **approved** as the sole automatic encoder; spool and
  timing pass by wide margins.

See [docs/SPIKE_RESULTS.md](docs/SPIKE_RESULTS.md) for findings,
numbers and what CI cannot prove. The Windows beta plan that
followed is [docs/WINDOWS_BETA_PLAN.md](docs/WINDOWS_BETA_PLAN.md).

## Tech stack

Rust core, native-drawn selection rectangle and floating toolbar
per OS (never a webview), Tauri 2 + vanilla TypeScript only for the
lazy expanded result/gear panel, created on demand and destroyed on
close, and native capture backends (Windows Graphics Capture,
ScreenCaptureKit, portal + PipeWire). Releases via GitHub Actions.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Bug reports and feature
requests go through GitHub issues; beta testers, start with
[docs/BETA.md](docs/BETA.md).

## Licence

AGPL-3.0-or-later. See [LICENSE](LICENSE).
