# CropLoop

**Tiny, frame-first, direct-to-GIF screen recorder for Windows, macOS and Linux.**

Place the frame, press record, get a small, sharp GIF. No account, no
watermark, no upload, no video formats — GIF only, done well.

CropLoop is a free and open-source (AGPL-3.0-or-later) tool for everyone: developers and technical writers making GIFs
for READMEs, documentation and bug reports, and anyone who wants
to show, not tell — a quick how-to for a colleague, a bug clip for
support, a moment worth sharing. AI agents are first-class users
too: agent mode (CLI/MCP, on the user's machine or headless) is
planned on the same recording core, with consent and audit
controls — see Platform support below.

> **Status: first Windows beta, 0.2.0-beta.2.** Windows only for now
> (Windows 10 version 2004+ / 11); macOS and Linux are later stages,
> and agent mode (CLI/MCP, headless) is planned after this beta.
> Spikes 1–4 are done (see
> [docs/SPIKE_RESULTS.md](docs/SPIKE_RESULTS.md)) and the Windows beta
> was built milestone by milestone (see
> [docs/WINDOWS_BETA_PLAN.md](docs/WINDOWS_BETA_PLAN.md)).

## Download

The beta installer will be published on the project's **GitHub
Releases** page — check there for `0.2.0-beta.2`, and download only
from that page. The beta installer is **unsigned**, so Windows
SmartScreen will warn on first run; verify the download against the
release's `SHA256SUMS` file first. Install instructions, the
SmartScreen walkthrough, known limitations and the tester checklist
are in [docs/BETA.md](docs/BETA.md). Changes are listed in
[CHANGELOG.md](CHANGELOG.md).

## Highlights

- Transparent, always-on-top capture frame with a click-through
  interior (Windows in this beta; macOS and Linux X11 planned, with
  region selection on a still frame on Linux Wayland, where floating
  frames are not possible).
- Record / pause / resume / stop, frame movable while recording,
  adjustable frame rate (5/10/12/15/20 fps, default 10), and
  recording-only hotkeys (Ctrl+Alt+Shift+P pause/resume,
  Ctrl+Alt+Shift+S stop).
- Small / Balanced / Sharp quality presets — no need to classify your
  content; the encoder choice is automatic.
- Cursor shown or hidden. (Click highlights are planned where the OS
  legitimately allows passive click detection; not in this beta.)
- Auto-save to `Pictures/CropLoop/` by default, and one main window
  in a media-player layout: preview above a bottom control bar with
  record/pause/stop/cancel, an elapsed clock, frame rate, quality,
  resolution preset (with large-file and downscale warnings), cursor
  and save options, plus settings, help, diagnostics and recovery.
  Welcome is a simple first-run dialog. Re-export smaller without
  re-recording, from a capped local spool with crash recovery.
- Local-only: no telemetry, no account, no network use.

## Platform support

| Platform | Minimum | Status |
| --- | --- | --- |
| Windows | 10 version 2004 / 11 | **Beta 0.2.0-beta.2** — Windows Graphics Capture, primary monitor |
| macOS | 13+ (Apple Silicon) | Planned — ScreenCaptureKit; Screen Recording permission required |
| Linux Wayland | GNOME / KDE | Planned — xdg-desktop-portal + PipeWire; global shortcuts need GNOME 48+ / portal 1.20+, with fallbacks on older desktops |
| Linux X11 | Cinnamon-class desktops | Planned — floating frame, after Wayland |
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

Rust core, native-drawn capture frame per OS, Tauri 2 + vanilla
TypeScript only for one lazy main window, native
capture backends (Windows Graphics Capture, ScreenCaptureKit,
portal + PipeWire). Releases via GitHub Actions.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Bug reports and feature
requests go through GitHub issues; beta testers, start with
[docs/BETA.md](docs/BETA.md).

## Licence

AGPL-3.0-or-later. See [LICENSE](LICENSE).
