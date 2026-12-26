# Clicks through the Settings tab on a virtual screen.
set -u
export DISPLAY=:9 TZ=Etc/GMT-11 HOME="${RUNNER_TEMP:-/tmp}/home" KAIROS_SERVER=http://127.0.0.1:8999 KAIROS_DIR="${RUNNER_TEMP:-/tmp}/demo-settings" XDG_CURRENT_DESKTOP=XFCE BROWSER="${RUNNER_TEMP:-/tmp}/browser"
unset WAYLAND_DISPLAY XDG_CONFIG_HOME; mkdir -p shots "$HOME/school" "$HOME/.local/bin"; failed=0
trap 'kill $(jobs -p) 2> /dev/null' EXIT
is() { echo "$1: $2"; [ "$2" = "$3" ] || { echo "  expected $3"; failed=1; }; }
shot() { import -window root "shots/$1.png"; }
click() { xdotool mousemove --window $w $1 $2; sleep .15; xdotool click 1; sleep "${3:-.8}"; }
folders() { python3 -c "import json; print(*json.load(open('$KAIROS_DIR/exclusions.json'))['roots'])"; }

printf '#!/bin/sh\necho "$1" > "%s.url"; exec curl -sL -o /dev/null "$1"\n' "$BROWSER" > "$BROWSER"; chmod +x "$BROWSER"; ln -sf "$BROWSER" "$HOME/.local/bin/xdg-open"; export PATH="$HOME/.local/bin:$PATH"; rm -f "$BROWSER.url"
python3 "$(dirname "$0")/demo.py" "$KAIROS_DIR" > /dev/null
echo '{"server":"http://127.0.0.1:8999","token":"kd_test","username":"ada"}' > "$KAIROS_DIR/account.json"
cp bin/kairos bin/kairosd "$HOME/.local/bin/"
python3 "$(dirname "$0")/signin.py" 2> /dev/null &
Xvfb :9 -screen 0 1400x900x24 > /dev/null 2>&1 & sleep 1
eval "$(dbus-launch --sh-syntax)"; xfwm4 --compositor=off > /dev/null 2>&1 & sleep 1
bin/kairosd 2> shots/kairosd-settings.log & bin/kairos-app & app=$!; sleep 4
w=$(xdotool search --onlyvisible --name "^Kairos$" | tail -1); xdotool windowsize $w 1024 646; sleep .5
click 688 34 1.5; shot settings
click 476 198; for i in $(seq 40); do xdotool search --onlyvisible --class zenity > /dev/null && break; sleep .5; done; sleep 2; shot folder-window
printf %s "$HOME/school" | xclip -selection clipboard > /dev/null; xdotool key slash; sleep .5; xdotool key ctrl+a ctrl+v; sleep .5; xdotool key Return; sleep 1.5; shot folder
is "skips the folder" "$(folders)" "$HOME/school"
click 923 213; is "takes it back" "$(folders)" ""
is "starts at login" "$(bin/kairos autostart)" off
click 942 304 1; shot switched; is "turns it on" "$(bin/kairos autostart)" on
click 942 304 1; is "and off" "$(bin/kairos autostart)" off
click 125 433; is "opens the site" "$(cat "$BROWSER.url")" http://127.0.0.1:8999/settings
click 910 450 9; shot copied; is "copies the report" "$(timeout 3 xclip -o -selection clipboard | head -1 | cut -c1-13)" "Kairos doctor"
click 923 537 1.5; shot signed-out; is "signs out" "$(ls "$KAIROS_DIR/account.json" 2> /dev/null)" ""
click 72 408 2.5; shot signed-in; is "signs in" "$(grep -o grace "$KAIROS_DIR/account.json")" grace
kill -0 $app || failed=1
exit $failed
