# Shared helpers for Spike 2 headless session scripts. Sourced, not run.
# Throwaway spike code: best-effort, log everything, never hang.

SPIKE2_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_ID="io.github.croploop.CropLoop"
OUT_DIR="${SPIKE2_OUT_DIR:-$SPIKE2_DIR/out}"
mkdir -p "$OUT_DIR"

log() { echo "[spike2] $*" >&2; }

# Re-exec inside a private session bus if we don't have one yet.
ensure_session_bus() {
  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
    log "no session bus; re-exec under dbus-run-session"
    # Via bash: scripts may lack the exec bit in git (contents-API upload).
    exec dbus-run-session -- bash "$0" "$@"
  fi
}

# XDG_RUNTIME_DIR must exist, mode 0700, for Wayland/PipeWire sockets.
ensure_runtime_dir() {
  if [ -z "${XDG_RUNTIME_DIR:-}" ] || [ ! -d "$XDG_RUNTIME_DIR" ]; then
    export XDG_RUNTIME_DIR="/tmp/spike2-runtime-$(id -u)"
    mkdir -p "$XDG_RUNTIME_DIR"
  fi
  chmod 700 "$XDG_RUNTIME_DIR" || true
}

# Portal identity: reverse-DNS app id backed by an installed .desktop
# file whose basename matches (plan §6). Scripts install it the same
# way an AppImage first run would: ~/.local/share/applications.
install_desktop_file() {
  local dest="$HOME/.local/share/applications"
  mkdir -p "$dest"
  cp "$SPIKE2_DIR/$APP_ID.desktop" "$dest/$APP_ID.desktop"
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$dest" >/dev/null 2>&1 || true
  fi
  log "installed $dest/$APP_ID.desktop"
}

# Some compositors (GNOME Shell in a container) want a system bus with
# logind. If none exists, stand up a private one + dbusmock logind
# template when available. Best-effort: failure is logged, not fatal.
ensure_system_bus_stub() {
  if [ -S /run/dbus/system_bus_socket ]; then
    return 0
  fi
  if ! command -v dbus-daemon >/dev/null 2>&1; then
    log "no system bus and no dbus-daemon; compositor may refuse"
    return 0
  fi
  local dir="/tmp/spike2-sysbus"
  mkdir -p "$dir"
  cat >"$dir/system.conf" <<EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <listen>unix:path=$dir/bus_socket</listen>
  <policy context="default">
    <allow user="*"/>
    <allow own="*"/>
    <allow send_destination="*" eavesdrop="true"/>
    <allow receive_sender="*" eavesdrop="true"/>
  </policy>
</busconfig>
EOF
  dbus-daemon --config-file="$dir/system.conf" --fork \
    --print-pid >"$dir/pid" 2>"$OUT_DIR/sysbus.log" || {
      log "private system bus failed to start (see sysbus.log)"
      return 0
    }
  export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$dir/bus_socket"
  log "private system bus at $DBUS_SYSTEM_BUS_ADDRESS"
  if python3 -c 'import dbusmock' >/dev/null 2>&1; then
    python3 -m dbusmock --system --template logind \
      >"$OUT_DIR/dbusmock.log" 2>&1 &
    log "dbusmock logind stub started (pid $!)"
  else
    log "python3-dbusmock not installed; no logind stub"
  fi
}

# PipeWire + WirePlumber: the portal hands out PipeWire nodes, and
# some backends refuse ScreenCast without a running PipeWire.
start_pipewire() {
  if command -v pipewire >/dev/null 2>&1; then
    pipewire >"$OUT_DIR/pipewire.log" 2>&1 &
    log "pipewire started (pid $!)"
  else
    log "pipewire binary not found"
  fi
  if command -v wireplumber >/dev/null 2>&1; then
    wireplumber >"$OUT_DIR/wireplumber.log" 2>&1 &
    log "wireplumber started (pid $!)"
  else
    log "wireplumber binary not found"
  fi
  sleep 2
}

# wait_for_socket <name> <seconds>: poll $XDG_RUNTIME_DIR/<name>.
wait_for_socket() {
  local name="$1" secs="${2:-20}" i=0
  while [ "$i" -lt "$secs" ]; do
    [ -S "$XDG_RUNTIME_DIR/$name" ] && return 0
    sleep 1
    i=$((i + 1))
  done
  return 1
}

# Force the portal backend for this desktop; without portals.conf the
# frontend guesses from XDG_CURRENT_DESKTOP, which D-Bus-activated
# processes may not have (see update_activation_env).
write_portals_conf() {
  local backend="$1" dir="$HOME/.config/xdg-desktop-portal"
  mkdir -p "$dir"
  printf '[preferred]\ndefault=%s\n' "$backend" >"$dir/portals.conf"
  log "portals.conf default=$backend"
}

# D-Bus-activated services (portal frontend/backend) inherit the bus
# daemon's environment, not this shell's later exports. Without
# WAYLAND_DISPLAY/XDG_CURRENT_DESKTOP the backend never starts and
# ScreenCast etc. are absent. Push our session env into the daemon.
update_activation_env() {
  if command -v dbus-update-activation-environment >/dev/null 2>&1; then
    dbus-update-activation-environment \
      WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP \
      XDG_SESSION_TYPE XDG_RUNTIME_DIR LIBGL_ALWAYS_SOFTWARE \
      >"$OUT_DIR/activation-env.log" 2>&1 || true
    log "activation environment updated"
  else
    log "dbus-update-activation-environment not found"
  fi
}

# Start the portal frontend explicitly (with our session env) instead
# of relying on D-Bus activation; the backend it activates then
# inherits WAYLAND_DISPLAY from the frontend.
start_portal() {
  local bin=""
  for cand in /usr/libexec/xdg-desktop-portal \
              /usr/lib/xdg-desktop-portal \
              /usr/libexec/xdg-desktop-portal/xdg-desktop-portal; do
    [ -x "$cand" ] && bin="$cand" && break
  done
  if [ -n "$bin" ]; then
    "$bin" --verbose >"$OUT_DIR/portal.log" 2>&1 &
    log "xdg-desktop-portal started (pid $!, $bin)"
    sleep 2
  else
    log "xdg-desktop-portal binary not found; relying on D-Bus activation"
  fi
}

# Run the probe with an overall timeout; always leave a JSON artifact.
run_probe() {
  local name="$1"
  export SPIKE2_SESSION="$name"
  log "running probe -> $OUT_DIR/$name.json"
  timeout --signal=TERM 150 python3 "$SPIKE2_DIR/probe.py" \
    --out "$OUT_DIR/$name.json" >"$OUT_DIR/$name.stdout.json"
  local rc=$?
  log "probe exit code: $rc"
  cat "$OUT_DIR/$name.json" 2>/dev/null || cat "$OUT_DIR/$name.stdout.json"
  return "$rc"
}

# Kill everything we backgrounded in this script.
teardown() {
  log "tearing down session processes"
  # shellcheck disable=SC2046
  kill $(jobs -p) >/dev/null 2>&1 || true
  sleep 1
  # shellcheck disable=SC2046
  kill -9 $(jobs -p) >/dev/null 2>&1 || true
}
