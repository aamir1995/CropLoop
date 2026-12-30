#!/usr/bin/env bash
# Spike 2: headless KDE (KWin) Wayland session + portal probe.
# kwin_wayland --virtual gives a virtual monitor with no seat/logind
# session. The KDE portal backend is selected via XDG_CURRENT_DESKTOP.
set -u
# shellcheck source=lib.sh
source "$(dirname "$0")/lib.sh"

export XDG_CURRENT_DESKTOP=KDE
export XDG_SESSION_DESKTOP=KDE
export XDG_SESSION_TYPE=wayland
export WAYLAND_DISPLAY=wayland-spike2
export LIBGL_ALWAYS_SOFTWARE=1
export KWIN_COMPOSE=O2ES
unset DISPLAY XAUTHORITY || true
ensure_session_bus "$@"
ensure_runtime_dir
install_desktop_file
ensure_system_bus_stub


trap teardown EXIT
start_pipewire

export SPIKE2_SESSION_STARTED=0
if command -v kwin_wayland >/dev/null 2>&1; then
  kwin_wayland --virtual --width 1280 --height 720 \
    --socket "$WAYLAND_DISPLAY" --no-lockscreen \
    >"$OUT_DIR/kwin.log" 2>&1 &
  log "kwin_wayland started (pid $!)"
  if wait_for_socket "$WAYLAND_DISPLAY" 30; then
    export SPIKE2_SESSION_STARTED=1
    log "wayland socket $WAYLAND_DISPLAY is up"
  else
    log "kwin socket never appeared; see kwin.log"
    tail -n 50 "$OUT_DIR/kwin.log" >&2 || true
  fi
else
  log "kwin_wayland binary not found"
fi

write_portals_conf kde
update_activation_env
start_portal
run_probe "kde"
exit $?
