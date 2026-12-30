# Plan v4: Tiny, Frame-First, Direct-to-GIF Recorder

**Status:** Revised after three review rounds; ready for Spikes 1–2
Spikes 1-4 complete; Windows beta milestones M0-M4 complete,
M5 beta hardening in progress (2026-12-30). No test hardware
available: testing runs on a Linux VM + GitHub Actions runners +
headless GNOME/KDE first, beta testers or rented cloud machines
only where CI cannot prove a behaviour; paid services need
explicit approval before spending.
**Date:** 2026-12-29
**Name:** **CropLoop** (decided 2026-12-29). LoopCap is
dropped. Domain and trademark clearance (§12) still required
before creating the public repo.

## 0. What changed from v3

The v3 review's fixes 1–3 are applied before spikes; fix 4 (spool
simplification) is adopted as the Spike 4 hypothesis; smaller edits
are folded in. Verified against primary sources: WGC cursor
capture arrived in Windows 10 version 2004 and border removal needs
build 20348+ plus user consent and a package capability; the
GlobalShortcuts portal binds once per session with the desktop
deciding keys (first-bind dialog on GNOME/KDE, KDE may leave a
shortcut unbound, installed `.desktop` file required outside
Flatpak/Snap); Azure Artifact Signing organizations now include
Australia, New Zealand, Japan, South Korea, Singapore, Switzerland,
Norway and Israel, while individuals remain US/Canada only.

Key v4 changes: Windows floor raised to 10 version 2004; Wayland
shortcuts bind once and are ignored while idle, and the window is
never hidden without a verified working stop control; the
frame-rate limiter always holds and emits the newest frame; spool
becomes record-then-encode with stop-and-save at the cap;
notification controls dropped; sharing-indicator stop must save
the take; native toolbar required (no Tauri toolbar fallback);
hotkey defaults move to Ctrl+Alt+Shift+P/S. The v3 architecture
(native frame, Wayland-first Linux, actual-timestamp timing,
staged delivery, budgets) stands.

Final amendments after the v4 review (same day, in place rather
than a v5): spool recovery after crash/quit and cache-folder
storage (§7); the stop-control rule no longer counts CLI stop and
launcher relaunch restores a Stop window (§6); GNOME portal
identity registration, minimum versions and Ubuntu 24.04 fallback
testing (§6); encode-tail budgets pinned to 800×450 @ 10 fps (§4);
Wayland 80%-spool warning and still-frame self-capture decided in
Spike 2 (§§6, 11). Plan revision stops here; remaining risks need
real machines.

## 0b. What changed from v2 (retained for the record)

1. **Wayland first on Linux; X11 is legacy/secondary.**
2. **Wayland flow redesigned:** select region on a still frame, hide
   our window, control recording without assuming tray, click
   highlights or a floating frame (§6).
3. **Native-drawn capture frame; Tauri only for lazy settings/
   preview/result windows.** No webview in the idle/frame path (§5).
4. **Timing quantizes actual monotonic frame timestamps**, not an
   assumed schedule; the stop clock sets the last frame's duration
   (§7).
5. **Capped compressed spool** of changed rectangles until the result
   screen closes, enabling "Re-export smaller" without re-recording
   (§7). This replaces v2's no-retention stance.
6. **Positioning:** "tiny, frame-first, direct to GIF" — not "nobody
   owns cross-platform" (XerahS exists, pre-1.0, Wayland recording
   rough; ShareX itself is going cross-platform).
7. **Budgets and spike thresholds fixed in advance** (§4, §11).
8. **Skip xcap as a dependency;** prototype native capture directly
   (WGC, ScreenCaptureKit, portal+PipeWire). xcap is desk-reference
   only.
9. **Staged platform order:** Windows → macOS → Wayland → X11 for
   beta milestones. Text frames and elapsed-time overlay move after
   first beta.
10. **Hotkeys:** multi-key chords; on Wayland bound once via the
    portal and ignored while idle (§6), elsewhere registered only
    while recording where the OS allows.
    **Encoder:** one automatic choice; users never classify content.
11. **Signing:** Windows unsigned beta acceptable; SignPath is an
    application, not a plan — Certum open-source certificate is the
    budgeted fallback. Apple Developer account **before** macOS
    beta, because signature changes reset Screen Recording
    permission. If the maintainer is an individual in Pakistan,
    Azure Artifact Signing is unavailable to an individual there
    (individuals: US/Canada only; organization list in §9).
12. **Spike timeboxes and staffing assumption stated** (§11); still to confirm who is building and what hardware is available.

## 1. Product and positioning

Free, open-source (AGPL), lightweight GIF screen recorder for
Windows, macOS and Linux. The workflow we keep: place a frame, record straight to GIF, move the
frame while recording, pause/resume, adjustable frame rate.

Differentiation is focus, not breadth: XerahS/ShareX are capture
suites (annotation, OCR, uploads, video); Kap/ScreenToGif/Peek are
single-platform; older frame-first tools are stale and lack Linux. We are the tiny
frame-first tool that does one job on all three OSes, with honest
per-OS flows where the OS forces them.

**Primary users (expanded 2026-12-30):** everyone, not just
developers: developers/technical writers making GIFs for
READMEs, docs and bug reports; average users showing a how-to,
sending a bug clip to support, or sharing a moment — and AI
agents of all kinds (coding, computer-use, QA) recording on the
user's machine or headless, for bug reproductions, PR before/after
proof, generated docs, and human review of agent actions. One
product, two front-ends over one shared core: human GUI (frame +
result window) and agent CLI/MCP, both driving the same session
crate; headless is the agent front-end with numeric region, no
display interaction. Features land in the core and surface in all
front-ends; no duplicated recording logic. Agent mode carries
consent/audit design: session identity, recording indicator,
human-granted revocable permission on user machines, audit log
everywhere, machine-readable errors, JSON metadata sidecar.
**Promise:** Place the frame, press record, get a small, sharp GIF.
No account, watermark, upload or video formats.

## 2. Decisions (unchanged)

GIF only (no MP4/WebM); editor may come later; AGPL acceptable;
lightweight/best-UX/smooth prioritized, stack and Linux approach
delegated; GitHub distribution with automated GitHub releases;
plan and spike before product code.

## 3. Scope

### First beta (in platform order §10)

- Native capture frame (Windows/macOS; X11 later): transparent,
  always-on-top, click-through interior, interactive border +
  toolbar outside the recorded area, drag/resize, size readout,
  numeric size, presets. Dual-contrast border; idle/recording/
  paused appearances clearly distinct.
- Wayland flow (§6): portal picker → still-frame region selection →
  hide window → record crop or picked window.
- Record/pause/resume/stop/cancel-discard. Frame movable while
  recording (floating-frame platforms); resize locked while
  recording, UI explains why.
- Hotkeys: proposed **Ctrl+Alt+Shift+P** pause/resume and
  **Ctrl+Alt+Shift+S** stop (Cmd+Option+Shift on macOS),
  configurable, conflict-tested against VS Code and common dev
  tools (Ctrl+Shift+Space/Enter clash there). On Windows/macOS/X11
  register only while recording where possible; on Wayland bind
  once through the portal and ignore presses while idle (§6).
  Shift+Space is not the default (spreadsheet/IME conflicts).
- Frame rate default 10 fps; options 5/10/12/15/20.
- Quality presets Small/Balanced/Sharp (encoder settings + scale;
  never content classification).
- Cursor shown/hidden where the backend supports it. Click
  highlights only where passive global click detection is legitimately
  available (Windows/macOS/X11) — **not on Wayland v1** (no portal
  for it; reading `/dev/input` via the `input` group is not an
  acceptable default permission ask).
- Auto-save to configurable folder (default `Pictures/<AppName>/`),
  timestamped; optional ask-first. Result screen: preview, size,
  dimensions/duration, dropped-frame count, soft size badge
  (>5 MB warn, >10 MB strong warn, thresholds confirmed at beta),
  **Re-export smaller** from the spool (§7), prominent Delete, Open
  folder, Copy file (file-URI clipboard so animation survives),
  Copy path, Record again.
- Identical-frame coalescing, max-duration safety stop (2 min
  default), permission onboarding, missing-portal diagnostics,
  settings persistence, no telemetry/account/network.

### After first beta

Text/title frames, elapsed-time overlay, click-highlight polish,
window/full-screen modes on floating-frame platforms, layer-shell
overlay enhancement on KDE/wlroots if Spike 2 proves it worthwhile,
editor (trim/delete frames/crop/captions) on the spool format,
winget/Homebrew/Flathub/AUR, i18n.

### Non-goals

MP4/WebM/APNG, audio, webcam, cloud sharing, app stores,
auto-update before signing, X11-first Linux design.

## 4. Budgets (fixed now; revised only with evidence)

| Metric | Budget |
|---|---|
| Idle RAM, frame shown, no webview alive | ≤ 60 MB private |
| Idle RAM, background, no window | ≤ 30 MB private |
| RAM with settings/result webview open | ≤ 150 MB private |
| Installer: Windows / macOS DMG / Linux .deb,.rpm | ≤ 20 / 25 / 20 MB |
| Linux AppImage / Flatpak | ≤ 150 MB |
| Cold start to frame visible | ≤ 1 s |
| Recording CPU, 800×450 @ 10 fps | ≤ 50% of one core, total |
| Click-through test | 0 dropped clicks in 100 scripted clicks inside the frame over an interactive app, including fast entry from outside the frame with an immediate click (so cursor polling cannot pass trivially); no border tearing on drag/resize across DPI |
| Encoder, UI clips (terminal/IDE, docs) | ≤ established frame-first tools' file size, with SSIM vs source no worse than theirs on the same clip (minus 0.005 tolerance) and zoomed text check — a fixed 0.98 could fail them on image-heavy pages |
| Encoder, smooth clip | ≤ 120% of best candidate's size at equal readability |
| Spool size, 800×450 UI clip, 30 s | ≤ 50 MB; hard cap 500 MB default |
| Stop tail (encode after Stop, §7) | At **800×450 @ 10 fps**: ≤ 10 s for a 30 s clip and ≤ 45 s for a 2 min clip on a mid-range laptop, with progress + cancel; spool retained on encode failure/cancel for retry. (1280×720 @ 15 fps measured and reported, no gate in v1.) |
| Timing | total duration error ≤ 10 ms over 2 min, incl. static periods and dropped frames |

## 5. Shell architecture: native frame, lazy webviews

**Rust core + native frame module + Tauri 2 for settings/preview/
result only (vanilla TypeScript, no UI framework), created lazily
and destroyed on close.** The frame — the always-present, idle-state
surface — is drawn natively per OS, removing both the partial
click-through hackery and webview RAM from the resting state.
Engine crates (core/capture/encode/spool) have no Tauri dependency.

Per-OS frame mechanics (Spike 1 validates):

- **Windows:** one native window shaped by `SetWindowRgn`
  (border + toolbar region; interior is not part of the window, so
  clicks reach other apps). Design the border inside the region
  because the region also clips drawing/shadows. `HTTRANSPARENT`
  is explicitly not used (same-thread only). Cursor-polling
  `WS_EX_TRANSPARENT` toggling is the comparison candidate.
- **macOS:** four native border windows + toolbar window,
  synchronized on move/resize, tested first (highest risk).
  Comparison candidate: single window with `ignoresMouseEvents`
  toggled by global/local mouse monitors. `hitTest` nil alone does
  not forward clicks to other apps and is not a mechanism.
- **Linux X11:** input shape (border + toolbar), standard.
- **Linux Wayland:** no floating frame in the baseline flow (§6);
  layer-shell overlay is an optional KDE/wlroots enhancement spike,
  never a GNOME assumption (Mutter has no layer-shell).

Toolbar: **native-drawn, required** (buttons, size/fps readouts,
state colours). A Tauri toolbar window would break the no-webview
idle budget (§4), so it is not a fallback; if native toolbar work
explodes, the budget or the shell choice is revisited explicitly,
not silently.

Qt 6/QML remains the documented fallback shell if native frame work
explodes, accepting LGPL packaging and FFI costs. Electron remains
rejected (size; whole-window click-through anyway).

## 6. Capture

`CaptureBackend` trait; **source stream + dynamic crop** (frame moves
mid-recording without restarting capture); crop as close to GPU as
possible, CPU copy cost measured against §4. Native backends from
the start; xcap is not a dependency.

- **Windows 10 version 2004+/11:** Windows Graphics Capture (the
  2004 floor exists because `IsCursorCaptureEnabled` arrived then;
  a 1903 floor cannot hide the cursor through WGC), DXGI fallback;
  HDR handling; protected content black-frame detection; per-monitor
  DPI; own windows excluded. The yellow capture border can only be
  removed on build 20348+ (Windows 11 / Server 2022), and even then
  needs user consent plus the `graphicsCaptureWithoutBorder`
  package capability — whether an unpackaged app can obtain it is a
  Spike 3 question, with MSIX/sparse-package identity or accepting
  the border on Windows 10 as outcomes. Spike 3 also tests regions
  at the screen edge, where the border may enter the crop.
- **macOS 13+, Apple Silicon only (decided 2026-12-30):** no Intel
  builds. Last Intel Macs shipped 2020 and macOS 26 dropped Intel;
  the developer audience has moved on, and a second architecture
  doubles untestable surface. Revisit only on clear beta demand.
  ScreenCaptureKit; logical-size default, Retina opt-in;
  own-window exclusion; permission onboarding including
  relaunch-after-grant and periodic re-confirmation on macOS 15+;
  stable signing identity before beta (§9).
- **Linux Wayland (the Linux product):** xdg-desktop-portal
  ScreenCast picker → PipeWire stream. Flow: pick monitor/window →
  **hide our window, then grab the still frame** (so our window
  cannot appear in the image) → show the selection window with that
  still frame and **select the region on it** → **hide our window
  again** (so it neither covers the demo nor appears in a monitor
  capture) → record the crop.
  **Shortcut model:** GlobalShortcuts binds once per session, not
  per take — bind at app start with preferred triggers, let the
  desktop decide the actual keys (first-bind dialog on GNOME/KDE;
  KDE may leave a shortcut with no key until confirmed), show the
  bound trigger in our UI, deep-link to desktop shortcut settings,
  and ignore presses while idle. Outside Flatpak/Snap the portal
  needs an installed `.desktop` file (GNOME refuses otherwise):
  .deb/.rpm install it; AppImage installs/refreshes it in
  `~/.local/share/applications` on first run (Spike 2 verifies,
  including AppImage path changes). Installing the file is not
  enough: before any portal call, the app must register its
  identity once per D-Bus connection via
  `org.freedesktop.host.portal.Registry.Register` with a
  reverse-DNS app id matching the `.desktop` basename
  (xdg-desktop-portal ≥ 1.20). **Minimum for portal shortcuts:
  GNOME 48+** (first GNOME GlobalShortcuts backend) with portal
  ≥ 1.20 for host-app registration. Ubuntu 24.04 ships GNOME 46 /
  portal 1.18 — no backend, no registry — so Spike 2 tests the
  fallback there explicitly: sharing-indicator stop plus launcher
  relaunch (below), and the UI must say shortcuts are unavailable
  rather than silently failing. **Support floor (decided
  2026-12-30):** current GNOME/KDE fully supported; Ubuntu 24.04
  fallback kept (honest UI, not separate code paths); anything
  older is unsupported — no testing, no fixes. The floor rises
  naturally as LTS releases roll forward; the X11 stage covers
  older desktops by design.
  **Never hide without a verified stop control:** before hiding,
  confirm at least one working path — a bound (non-empty) shortcut
  trigger, or a sharing indicator that Spike 2 has confirmed
  actually appears and stops capture on that desktop. CLI/IPC stop
  (`<app> stop|pause`) does **not** count toward this rule: it
  exists whenever the app runs, so counting it would make the rule
  vacuous; it remains a power-user extra. If no qualifying control
  is verified, keep the window visible with a warning instead of
  trapping the user. Relaunching the app from the launcher/dock
  during recording must bring back a window with a Stop button
  (single-instance activation), on every platform. **Stopping from the sharing indicator must save the take**
  (portal session-closed finalizes the spool and encodes).
  Notification controls are dropped: banners can land inside the
  recording. **No tray assumption** (stock GNOME has no
  tray host; StatusNotifierItem used opportunistically where a host
  exists, app fully operable without it). No click highlights.
  Cursor per portal cursor mode. Restore tokens where supported.
  Missing portal backend → error naming the package per desktop.
  Must-pass: GNOME Wayland, KDE Wayland. NVIDIA+Wayland in matrix.
- **Linux X11 (legacy):** direct capture + floating frame.
  Must-pass: one X11 desktop (Cinnamon proposed); Xfce/MATE/older
  installs best-effort.
- Multi-monitor: region within one monitor, clamped. Display
  disconnect/scale change mid-recording: stop cleanly, save take.

## 7. Timing, spool, encoding

- **Timing from reality:** each frame carries a monotonic capture
  timestamp. Presentation time = actual elapsed minus paused
  intervals, quantized to centiseconds by rounding the *actual*
  timestamp (`q = round(pts × 100)`), enforced strictly increasing
  with minimum delay 2 cs (smaller delays are clamped by decoders);
  frames quantizing to the same tick coalesce. Static screens may
  deliver no frames — that is fine, the next frame's timestamp (or
  the stop clock, which sets the final frame's duration) carries
  the gap. Dropped frames advance timestamps; playback stays
  real-time.
- **Frame-rate limiter holds the newest frame:** when capture
  delivers faster than the target fps, never discard the latest
  change — hold it and emit on the next limiter tick, so a single
  change followed by a static screen still reaches the GIF. Emit
  immediately at record start and on resume; flush the held frame
  on stop before the final duration is set. Unit test: one change,
  then static, at every fps preset.
- **Spool:** during recording, compressed changed rectangles +
  timestamps + overlay metadata are written to a capped spool file
  in the **app cache folder** (Linux `$XDG_CACHE_HOME/<app>/`,
  macOS `~/Library/Caches/<app>/`, Windows
  `%LOCALAPPDATA%\<app>\Cache\`) — never `/tmp`, which is tmpfs
  (RAM-backed) on many Linux distributions and flushed at boot.
  Default cap 500 MB; private permissions; deleted when the result
  screen closes or on explicit discard. **A crash or quit never
  silently loses a take:** the spool is the only copy until
  encoding finishes, so on next launch the app offers to recover
  (encode) or discard any leftover spool, including a partial take
  up to the last complete chunk after a crash mid-recording.
  Quitting during encoding keeps the spool and says so; cancelling
  an encode does **not** discard the take — it returns to the
  result screen with Retry encode and explicit Discard. Format
  chosen in Spike 4 (keyframe + dirty-rect, lossless codec such as
  PNG/WebP-lossless/QOI+compression — measured, not assumed).
  **Record to the spool, encode after Stop** (Spike 4 hypothesis,
  adopted unless measurements reject it): no concurrent encoder
  competing with capture — concurrent gifski is unlikely to fit the
  §4 recording-CPU budget — and no streaming fallback path to
  maintain. Cost is a longer wait after Stop, bounded by the §4
  tail budgets for 30 s and 2 min clips, with progress and cancel;
  on encode failure the spool is retained for retry. The spool then
  powers **Re-export smaller** (scale/fps/quality) and is the future
  editor's session format. **At the cap, recording stops and the
  take is saved** (warn at 80% of cap; cap configurable) — a
  predictable auto-stop instead of a degraded streaming mode. On
  Wayland the window is hidden while recording, so how the 80%
  warning appears (desktop notification, which may itself land in
  the recording, vs silent auto-stop explained on the result
  screen, vs a pre-record estimate) is decided in Spike 2.
- **Back-pressure:** byte-capped queue to the spool writer. If
  disk/spool writing falls behind, drop incoming frames (subject to
  the hold-newest rule above), advance timestamps, count and report
  drops on the result screen.
- **Encoder:** one automatic choice from Spike 4 (gifski vs
  dirty-rect/UI encoder vs established tools on terminal-typing, docs-scroll,
  smooth-animation clips; bytes, readability, tail, peak memory,
  spool size). Internal content-adaptive switching only if it is
  invisible to users and clearly wins; no user-facing content modes.
  Overlays composite from metadata at encode time, so re-export can
  change them later.

## 8. Repo, licence, privacy

Single GitHub monorepo: `crates/` (core, capture, encode/spool,
native-frame), `src-tauri/` (lazy windows), `src/` (frontend),
`docs/`, `.github/workflows/`. AGPL-3.0-or-later + third-party
notices; DCO, no CLA — conscious lock-in (no later relicensing,
dual-licensing or AGPL-incompatible stores). Local-only recordings;
spool lives in the app cache folder, is offered for recovery after
a crash/quit, and is deleted on result-close/discard; no telemetry;
opt-in anything later.

## 9. Distribution, releases, signing

- CI per PR: fmt, clippy, tests, typecheck, build ×3 OSes.
- Tag `v*` → GitHub Actions matrix → **draft** release, human
  publishes: Windows NSIS installer, macOS DMG (arm64),
  Linux .deb/.rpm + AppImage/Flatpak decided in Spike 5 (AppImage
  WebKitGTK/PipeWire bundling fragility vs Flatpak portal fit and
  auto-save filesystem permissions). SHA256SUMS, changelog, semver.
- Signing: Windows beta unsigned with SmartScreen docs; apply to
  SignPath once reputation exists. **Certum open-source certificate
  is the budgeted fallback** (~€49 cloud/SimplySign when checked):
  publisher shows the maintainer's legal name with an "Open Source
  Developer" prefix, and CI signing needs the one-time-code secret
  stored as a protected GitHub environment secret (required
  reviewer) using a reviewed, pinned signing tool — whoever holds
  that secret can sign as the maintainer — or a manual signing
  step. Azure Artifact Signing only if eligibility allows:
  organizations in US, Canada, EU, UK, Australia, New Zealand,
  Japan, South Korea, Singapore, Switzerland, Norway, Israel;
  individual developers US/Canada only. **Apple
  Developer account ($99/yr) before macOS beta** — notarization plus
  stable signature so Screen Recording permission survives updates.
  Auto-update only after signing/updater keys exist and are backed
  up.

## 10. Staged delivery

1. **Windows beta** — native frame, WGC, pipeline, spool, result.
   Human front-end first; nothing in the beta may hard-code
   human-only assumptions that would block agent mode.
2. **Agent mode** — CLI + MCP server over the same session core,
   headless operation, consent/indicator/audit design, JSON
   metadata. After first public beta (decided 2026-12-30), before
   macOS, reusing proven Windows capture.
3. **macOS beta** — four-border-window frame, ScreenCaptureKit,
   signed/notarized from first beta.
4. **Wayland beta** — portal/PipeWire still-frame flow, GNOME+KDE.
5. **X11** — floating frame on Cinnamon-class desktops.
6. **v1.0** — all four, budgets met, docs, launch.
Then: text frames, elapsed overlay, editor, package managers, i18n.

## 11. Spikes (timeboxed; staffing assumption: one developer)

Developer-days, not calendar. No test hardware: Spike 1 runs as
automated hit-test/capture probes on GitHub-hosted Windows/macOS
runners (public repo = free standard runners; private repo draws
on the monthly included compute), Spike 2 in headless GNOME
(gnome-shell --headless --virtual-monitor) and KWin virtual
sessions on Linux runners/VM, with portal consent dialogs and
real-display behaviours (DPI tearing, NVIDIA+Wayland, sharing
indicator, permission re-prompts) explicitly marked unproven by CI
and closed later via beta testers or a short rented cloud
Mac/Windows session. Team size/weekly time still to confirm.

1. **Native frame click-through — 3 days.** Windows `SetWindowRgn`
   vs cursor-polling; macOS four border windows vs
   `ignoresMouseEvents` toggling. Pass = §4 click/RAM/tearing
   budgets. Run first, with Spike 2.
2. **Wayland flow — 3 days.** GNOME+KDE: picker → still-frame
   selection → hide → record crop; restore tokens; control paths
   (bind-once GlobalShortcuts reality per desktop incl. unbound KDE
   shortcuts and `.desktop` installation from AppImage, verified
   stop control before hiding (CLI does not count), sharing-
   indicator stop saves the take, launcher relaunch restores a Stop
   window, Registry.Register identity + GNOME 48/portal 1.20
   minimums, Ubuntu 24.04 fallback, still frame grabbed while our
   window is hidden, 80%-spool warning while hidden); layer-shell
   overlay test on
   KDE/wlroots as optional enhancement. Pass = complete record/stop
   cycle on both desktops with no tray and no floating frame.
3. **Native capture — 4 days.** WGC + ScreenCaptureKit prototypes:
   dynamic crop moving mid-recording, CPU vs §4, own-window
   exclusion, HDR, cursor show/hide, screen-edge regions, yellow
   border removal on Windows 11 (consent + capability, unpackaged
   feasibility), macOS permission/re-prompt behaviour.
4. **Encoder + spool — 3 days.** Head-to-head vs established tools (§7);
   record-then-encode vs concurrent CPU/tail measurements; spool
   format/size/throughput and cap auto-stop; re-export; 2-min soak;
   timing verification incl. static periods and the hold-newest
   limiter test. Pass = §4 encoder/spool/timing budgets.
5. **Packaging — 2 days.** Tag → draft release, all artifacts,
   AppImage vs Flatpak, clean-VM installs, sizes vs §4,
   SmartScreen/Gatekeeper, gifski/libimagequant CI build needs,
   Certum/SignPath requirements check.

## 12. Name

LoopCap dropped (Cap ships on all three OSes; search confusion).
Preliminary checks already reject: Giflet (existing Linux GIF
recorder + mobile GIF maker), FrameLoop/Loopframe, LoopShot,
Gifshot, FrameCast, Looplet (existing Mac screen-to-GIF app).
Registry checks done 2026-12-29: **Gifpane** and **CropLoop** are
both clean on GitHub (user + repos), crates.io, npm, PyPI, AUR and
Homebrew; Gifpane risks confusion with the active GIF Panel editor,
CropLoop is descriptive with zero collisions. Coined Gifette/
Loopette spot-checked clean on GitHub/crates.io. This is not a
clearance: domain availability and trademark search still required
before the public repo. **CropLoop picked on 2026-12-29.**

## 13. Risks

| Risk | Mitigation |
|---|---|
| Native frame work per OS is larger than estimated | Spike 1 first, timeboxed; native toolbar required by budget; Qt fallback or explicit budget revision |
| Wayland control path weak on GNOME (shortcuts/tray) | Multiple control paths incl. sharing indicator + CLI/IPC; Spike 2 on real GNOME/KDE |
| XerahS/ShareX cross-platform momentum | Focus positioning: tiny, frame-first, GIF-only |
| Spool complexity/privacy/disk | Cap with stop-and-save, cache-folder storage, crash recovery, delete-on-close, measured in Spike 4 |
| Encoder loses to established tools on UI clips | §4 threshold; dirty-rect candidate; automatic choice |
| Signing rejection/cost; macOS permission resets | Certum fallback budgeted; Apple account before mac beta |
| Solo-developer bandwidth across 4 platform flows | Staged delivery §10; text/elapsed deferred; timeboxes |
| Name collisions | §12 checks before public repo |

## 14. Remaining open questions

1. Who is building this and how much time per week? (Hardware:
   none available; testing per §11.)
2. Apple Developer account ($99/yr) before macOS beta: approved?
3. Spool cap (500 MB, stop-and-save), cache-folder storage with
   crash recovery, delete-on-result-close: OK? Certum publisher
   showing your legal name: OK?
4. Staged order Windows → macOS → Wayland → X11: OK, or is Linux
   needed earlier for your own use?

---

*Plan v4, living document. Spikes and Windows milestones proceed
through review gates; no test hardware, testing per §11.*
