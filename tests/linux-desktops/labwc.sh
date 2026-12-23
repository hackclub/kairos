set -euo pipefail
. "$(dirname "$0")/lib.sh"

trap '[ $? = 0 ] || tail -40 /tmp/desktop.log' EXIT
export XDG_RUNTIME_DIR=/tmp/xdg
mkdir -m 700 -p "$XDG_RUNTIME_DIR"
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman labwc >/tmp/desktop.log 2>&1 &
wait_for test -S "$XDG_RUNTIME_DIR/wayland-0" || { cat /tmp/desktop.log; exit 1; }
export WAYLAND_DISPLAY=wayland-0 DISPLAY=:0 BACKEND=wlr-toplevel TYPE="wtype a"
. "$(dirname "$0")/toplevels.sh"
