#!/usr/bin/env bash
# Spike 2: headless GNOME Wayland session + portal probe.
# Works for both the Ubuntu 24.04 fallback case (GNOME 46 / portal
# 1.18: no Registry, no GlobalShortcuts backend) and a current GNOME
# (48+: both should exist). The probe report says which one we got.
set -u
# shellcheck source=lib.sh
source "$(dirname "$0")/lib.sh"

export XDG_CURRENT_DESKTOP=GNOME
export XDG_SESSION_DESKTOP=gnome
export XDG_SESSION_TYPE=wayland
export WAYLAND_DISPLAY=wayland-spike2
export LIBGL_ALWAYS_SOFTWARE=1
unset DISPLAY XAUTHORITY || true
ensure_session_bus "$@"
ensure_runtime_dir
install_desktop_file
ensure_system_bus_stub


trap teardown EXIT
start_pipewire

export SPIKE2_SESSION_STARTED=0
if command -v gnome-shell >/dev/null 2>&1; then
  gnome-shell --wayland --headless --no-x11 \
    --virtual-monitor 1280x720 \
    --wayland-display "$WAYLAND_DISPLAY" \
    >"$OUT_DIR/gnome-shell.log" 2>&1 &
  log "gnome-shell started (pid $!)"
  if wait_for_socket "$WAYLAND_DISPLAY" 30; then
    export SPIKE2_SESSION_STARTED=1
    log "wayland socket $WAYLAND_DISPLAY is up"
  else
    log "gnome-shell socket never appeared; see gnome-shell.log"
    tail -n 50 "$OUT_DIR/gnome-shell.log" >&2 || true
  fi
else
  log "gnome-shell binary not found"
fi

write_portals_conf gnome
update_activation_env
start_portal
run_probe "gnome"
exit $?
