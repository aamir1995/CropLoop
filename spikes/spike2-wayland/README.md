# Spike 2 — Wayland flow probe (throwaway)

CropLoop plan: `docs/PLAN_V4.md` §6 (Wayland capture/shortcuts) and
§11 Spike 2. No test hardware, so this runs in headless
GNOME/KDE sessions on CI. Nothing here is product code.

## What this probe does

`probe.py` (Python + `dbus-next`, pure Python — chosen over Rust/zbus
because the portal is plain D-Bus, this is throwaway, and CI
containers then need no Rust toolchain; the product will use ashpd):

1. **Environment**: desktop/session env vars, OS release, whether the
   app-id `.desktop` file is installed.
2. **Registry.Register first** — before any other portal call, per
   plan §6 — with app id `io.github.croploop.CropLoop`
   (reverse-DNS, matching the installed `.desktop` basename).
   Reports ok / unavailable (portal < 1.20) / error.
3. **Portal interfaces**: introspects `/org/freedesktop/portal/desktop`
   and reads `version` for ScreenCast, GlobalShortcuts and the host
   Registry.
4. **ScreenCast**: CreateSession → SelectSources (monitor, embedded
   cursor, persist mode for restore tokens) → Start. Reports streams
   returned, a timeout (consent/picker dialog nobody can click
   headless), or an error. Every step is timeboxed; it never hangs.
5. **GlobalShortcuts**: CreateSession → BindShortcuts for
   `pause`/`stop` with preferred triggers `CTRL+ALT+SHIFT+p/s`.
   Reports actual bound trigger descriptions, including the KDE
   "bound but no key assigned" case (empty trigger = **not** a
   verified stop control under the plan's hide rule).

Output: one JSON report on stdout and `--out FILE`; human summary on
stderr. Exit 0 when detection completed — findings are data, including
"portal absent". Non-zero only on probe bugs (120 s watchdog).

`scripts/run-gnome.sh` / `scripts/run-kde.sh` start a private session
bus (`dbus-run-session`), PipeWire + WirePlumber, a headless
compositor (`gnome-shell --headless --virtual-monitor 1280x720` /
`kwin_wayland --virtual`), install the `.desktop` file into
`~/.local/share/applications`, run the probe, and tear down. If the
compositor fails to start, the probe still runs and the report says
`spike2_session_started: "0"`; session logs land in `out/`.

`ci/spike2.yml` — copy to `.github/workflows/spike2.yml` (assumes the
spike at `spikes/spike2-wayland/`). Four jobs:

| Job | Case |
|---|---|
| gnome-ubuntu2404-fallback | Ubuntu 24.04 = GNOME 46 / portal 1.18 fallback |
| gnome-fedora-current | Fedora container = GNOME 48+ / portal ≥ 1.20 |
| kde-ubuntu2404 | Plasma 5.27-era KWin + portal-kde |
| kde-fedora-current | KDE 6 / portal ≥ 1.20 |

Fedora containers are used for "current" because `ubuntu-latest` is
24.04, which cannot exercise Registry/GlobalShortcuts on GNOME at
all. JSON reports + session logs upload as artifacts either way.

## Pass criteria (plan §11 Spike 2) vs what this proves

Spike 2 passes on: *complete record/stop cycle on GNOME and KDE with
no tray and no floating frame*, including restore tokens, verified
stop control before hiding, sharing-indicator stop saving the take,
launcher relaunch restoring a Stop window, Registry identity,
Ubuntu 24.04 fallback, still frame grabbed while hidden, and the 80%
spool warning while hidden.

This probe is only the first slice — the portal surface. It can
prove/disprove in CI:

- Registry.Register acceptance and ordering requirements per desktop.
- ScreenCast/GlobalShortcuts presence + versions per desktop/version.
- Whether CreateSession/SelectSources/BindShortcuts complete without
  a dialog, block on one (timeout), or error — and exact error names.
- Bound vs unbound shortcut triggers as the desktop reports them.
- Ubuntu 24.04 fallback shape (see below).

It does **not** yet prove: PipeWire frame consumption, still-frame
region selection, crop recording, restore-token reuse across
sessions, or a full record/stop cycle. Those are the next Spike 2
steps once the portal surface is known per desktop.

## What CI cannot prove (needs real desktop / beta testers)

- **Consent dialog UX**: picker and first-bind dialogs appear (or
  time out) headless; whether a human can complete them, and what
  they look like, is unproven. A `timeout` on Start/BindShortcuts in
  CI is expected, not a failure of the flow.
- **Sharing indicator**: presence, appearance, and stop-saves-take
  behaviour on GNOME/KDE. Until confirmed per desktop, it does not
  count as a verified stop control (plan §6).
- **NVIDIA + Wayland**, real-display DPI/scale, multi-monitor.
- **80% spool-cap warning while hidden** — mechanism decision needs
  a visible desktop to judge banner contamination.
- **Still frame while hidden** self-capture check needs real frames.
- Layer-shell overlay on KDE/wlroots (optional enhancement) — not
  probed here.

## Ubuntu 24.04 fallback expectations

GNOME 46 / xdg-desktop-portal 1.18: no host Registry
(`registry_register: unavailable`), no GNOME GlobalShortcuts backend
(`global_shortcuts: unavailable`), ScreenCast present. Product
consequence per plan: UI must say shortcuts are unavailable; stop
control falls back to sharing indicator (once confirmed) + launcher
relaunch Stop window; window is not hidden without a verified stop
control. The fallback job passing = probe reports exactly that shape
cleanly, with no hang and no silent failure.

## Run locally

```sh
python3 -m pip install dbus-next   # or --break-system-packages
python3 probe.py                   # no session: reports unavailable, exit 0
bash scripts/run-gnome.sh          # needs gnome-shell etc. installed
bash scripts/run-kde.sh            # needs kwin_wayland etc. installed
```
