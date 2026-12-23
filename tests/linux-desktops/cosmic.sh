set -euo pipefail
. "$(dirname "$0")/lib.sh"

trap '[ $? = 0 ] || tail -40 /tmp/desktop.log' EXIT
export XDG_RUNTIME_DIR=/tmp/xdg
mkdir -m 700 -p "$XDG_RUNTIME_DIR"
Xvfb :7 -screen 0 1280x800x24 >/tmp/xvfb.log 2>&1 &
wait_for test -S /tmp/.X11-unix/X7
DISPLAY=:7 COSMIC_BACKEND=winit LIBGL_ALWAYS_SOFTWARE=1 cosmic-comp >/tmp/desktop.log 2>&1 &
wait_for sh -c 'ls "$XDG_RUNTIME_DIR" | grep -qx "wayland-[0-9]"' || { cat /tmp/desktop.log; exit 1; }
WAYLAND_DISPLAY=$(ls "$XDG_RUNTIME_DIR" | grep -x "wayland-[0-9]")
export WAYLAND_DISPLAY DISPLAY=:0 BACKEND=cosmic TYPE="env DISPLAY=:7 xdotool key a"
# Without a window manager there, nothing gives COSMIC's own window the keyboard.
wait_for env DISPLAY=:7 xdotool search --onlyvisible --class . windowfocus || env DISPLAY=:7 xwininfo -root -tree
. "$(dirname "$0")/toplevels.sh"
