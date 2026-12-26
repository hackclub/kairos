# Runs kairosd under a real panel on a virtual screen and clicks its tray icon, taking a picture after each step.
set -u
export DISPLAY=:9 TZ=Etc/GMT-11 KAIROS_SERVER=http://127.0.0.1:9 KAIROS_DIR="${RUNNER_TEMP:-/tmp}/demo" XDG_CURRENT_DESKTOP=XFCE
unset WAYLAND_DISPLAY; mkdir -p shots; failed=0
trap 'kill $(jobs -p) 2> /dev/null' EXIT
is() { echo "$1: $2"; [ "$2" = "$3" ] || { echo "  expected $3"; failed=1; }; }
shot() { import -window root "shots/$1.png"; }
open() { pgrep -x kairos-app | wc -l; }
click() { xdotool mousemove "$1" "$2"; sleep .15; xdotool click "${@:3}" 1; sleep 1.2; }
# The panel's height follows its rows, and a project can drop below a minute between two clicks.
button() { eval "$(xdotool getwindowgeometry --shell "$(xdotool search --onlyvisible --name '^Kairos$' | tail -1)")"; click $((X + $1)) $((Y + HEIGHT - 24)); }
status() { curl -s localhost:24816/v1/status | python3 -c "import json,sys; print(json.load(sys.stdin)['$1'])"; }

python3 "$(dirname "$0")/demo.py" "$KAIROS_DIR" > /dev/null
Xvfb :9 -screen 0 1400x900x24 > /dev/null 2>&1 & sleep 1
eval "$(dbus-launch --sh-syntax)"; xfwm4 --compositor=off > /dev/null 2>&1 & xfce4-panel > /dev/null 2>&1 & xterm -geometry 80x20+100+400 & sleep 5
bin/kairosd 2> shots/kairosd.log & sleep 6
shot tray; IFS=, read -r x y <<< "$(convert shots/tray.png txt:- | grep -i '#7A70E6' | head -1 | cut -d: -f1)"
[ -n "${y:-}" ] || { echo "the tray icon was not found"; exit 1; }
x=$((x + 4)); y=$((y + 6)); echo "icon: $x $y"

click $x $y; shot panel; is "opens" "$(open)" 1
click 300 500; is "closes for a click elsewhere" "$(open)" 0
click $x $y; click $x $y; is "closes for the icon" "$(open)" 0
click $x $y --repeat 2 --delay 120; is "a double click opens it" "$(open)" 1
button 80; button 50; shot paused; is "pauses" "$([ "$(status paused_until)" != None ] && echo yes)" yes
button 80; is "resumes" "$(status paused_until)" None
xdotool key Escape; sleep .6; is "Escape closes it" "$(open)" 0
click $x $y; click $((X + 315)) $((Y + 175)); sleep 1; is "Sign in closes it" "$(open)" 0
# The server in KAIROS_SERVER isn't there.
is "asks kairosd to sign in" "$(status signin)" "{'failed': {'reason': \"can't reach the server\"}}"
click $x $y; shot signin; button 260; sleep 1.5; shot window; is "opens the window" "$(pgrep -af 'kairos-app$' | wc -l)" 1
timeout 10 bin/kairos-app; is "one window" "$(open)" 1; pkill -x kairos-app; sleep .3
python3 "$(dirname "$0")/frames.py" "$KAIROS_DIR"; sleep 2
# Past "Open Kairos" and "Open dashboard".
frames() { xdotool mousemove $x $y; sleep .15; xdotool click 3; sleep 1; shot "$1"; xdotool key Down Down Down; sleep .3; xdotool key Return; sleep 3; }
frames menu; shot tray-frames; is "Your frames opens the app" "$(pgrep -af 'kairos-app frames$' | wc -l)" 1; first=$(pgrep -x kairos-app)
frames menu-again; is "and once more leaves that one" "$(pgrep -x kairos-app)" "$first"; pkill -x kairos-app; sleep .3
pkill -x kairosd; exit $failed
