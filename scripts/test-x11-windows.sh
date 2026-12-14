#!/bin/bash
# The X11 application-window tests (src/capture/linux_x11win*.rs) on a
# desktop of their own: Xvfb with kwin_x11 as the window manager, on a D-Bus
# session of its own (nothing reaches the desktop this runs on).
#
#   scripts/test-x11-windows.sh            # unit + live cases
#   DISPLAY=:0 cargo test --lib x11 -- --ignored --nocapture --test-threads=1
#                                          # the same on a real X11 desktop
#
# Needs Xvfb and kwin_x11 (any EWMH window manager: WM=openbox ...).
set -euo pipefail
cd "$(dirname "$0")/.."
WM=${WM:-kwin_x11}
for n in $(seq 90 130); do
  [ -e /tmp/.X11-unix/X$n ] || { D=:$n; break; }
done
Xvfb "$D" -screen 0 1600x900x24 +extension Composite -nolisten tcp >/dev/null 2>&1 &
XVFB=$!
trap 'kill $XVFB 2>/dev/null || true' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X${D#:}" ] && break; sleep 0.1; done
cargo test --lib x11 --no-run >/dev/null 2>&1
env -u WAYLAND_DISPLAY DISPLAY="$D" XDG_SESSION_TYPE=x11 QT_QPA_PLATFORM=xcb \
  dbus-run-session -- bash -c "
    $WM >/dev/null 2>&1 &
    WMPID=\$!
    sleep 2
    cargo test --lib x11 -- --include-ignored --nocapture --test-threads=1 2>&1 | grep -vE '^\s+(Compiling|Running)|^warning|^\s*\|'
    status=\${PIPESTATUS[0]}
    kill \$WMPID 2>/dev/null
    exit \$status"
