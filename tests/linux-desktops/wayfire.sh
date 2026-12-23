set -euo pipefail
. "$(dirname "$0")/lib.sh"

trap '[ $? = 0 ] || tail -40 /tmp/desktop.log' EXIT
export XDG_RUNTIME_DIR=/tmp/xdg
mkdir -m 700 -p "$XDG_RUNTIME_DIR"
printf '[core]\nplugins = foreign-toplevel place\nxwayland = true\n' >/tmp/wayfire.ini
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman wayfire -c /tmp/wayfire.ini >/tmp/desktop.log 2>&1 &
wait_for sh -c 'ls "$XDG_RUNTIME_DIR" | grep -qx "wayland-[0-9]"' || { cat /tmp/desktop.log; exit 1; }
WAYLAND_DISPLAY=$(ls "$XDG_RUNTIME_DIR" | grep -x "wayland-[0-9]")
export WAYLAND_DISPLAY DISPLAY=:0 BACKEND=wlr-toplevel TYPE="wtype a"
. "$(dirname "$0")/toplevels.sh"
