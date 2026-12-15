#!/bin/bash
# The GNOME application-window tests (src/capture/linux_gnome*.rs) in a
# GNOME Shell of their own: headless, on a D-Bus session, Wayland socket,
# dconf and extensions directory of their own (nothing reaches the desktop
# this runs on, nor its settings).
#
#   scripts/test-gnome-windows.sh <lunaris>/agent/gnome-extension/lunaris-windows@lunaris
#
# Needs gnome-shell (45 or newer), gjs and PipeWire.
set -euo pipefail
cd "$(dirname "$0")/.."
EXT=$(realpath "${1:?give the directory of the extension (lunaris agent/gnome-extension/lunaris-windows@lunaris)}")
T=$(mktemp -d)
trap 'rm -rf -- "$T"' EXIT
mkdir -p "$T/config" "$T/data/gnome-shell/extensions" "$T/cache"
cp -r "$EXT" "$T/data/gnome-shell/extensions/"
cargo test --lib gnome --no-run >/dev/null 2>&1
SOCKET=lunaris-gnome-test-$$
env -u DISPLAY -u KDE_FULL_SESSION -u KDE_SESSION_VERSION -u DESKTOP_SESSION \
  XDG_CONFIG_HOME="$T/config" XDG_DATA_HOME="$T/data" XDG_CACHE_HOME="$T/cache" \
  XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY=$SOCKET \
  dbus-run-session -- bash -c "
    gnome-shell --headless --wayland --no-x11 --wayland-display=$SOCKET --virtual-monitor 1920x1080 > '$T/shell.log' 2>&1 &
    SHELL_PID=\$!
    for _ in \$(seq 60); do
      gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.freedesktop.DBus.Properties.Get org.gnome.Shell ShellVersion >/dev/null 2>&1 && break
      sleep 0.5
    done
    gnome-extensions enable lunaris-windows@lunaris
    sleep 1
    cargo test --lib gnome -- --include-ignored --nocapture --test-threads=1 2>&1 | grep -vE '^\s+(Compiling|Running)|^warning|^\s*\|'
    status=\${PIPESTATUS[0]}
    kill \$SHELL_PID 2>/dev/null
    wait \$SHELL_PID 2>/dev/null
    exit \$status"
