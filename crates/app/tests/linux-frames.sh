# Looks at made-up frames on a virtual screen, deletes one, moves one and checks what kairosd wrote.
set -u
export DISPLAY=:9 TZ=Etc/GMT-11 KAIROS_SERVER=http://127.0.0.1:9 KAIROS_DIR="${RUNNER_TEMP:-/tmp}/demo-frames" XDG_CURRENT_DESKTOP=XFCE
unset WAYLAND_DISPLAY; mkdir -p shots; failed=0
trap 'kill $(jobs -p) 2> /dev/null' EXIT
is() { echo "$1: $2"; [ "$2" = "$3" ] || { echo "  expected $3"; failed=1; }; }
shot() { import -window $w "shots/$1.png"; }
click() { xdotool mousemove --window $w $1 $2; sleep .15; xdotool click 1; sleep "${3:-.6}"; }
pictures() { ls "$KAIROS_DIR/frames/$today" | grep -c jpg; }
wrote() { cat "$KAIROS_DIR"/events-*.jsonl | python3 -c "
import json,sys
for e in map(json.loads,sys.stdin):
    if e['kind']=='$1': print(*[e[k] if isinstance(e[k],str) else ','.join(e[k]) for k in sys.argv[1:]])" "${@:2}"; }
nth() { python3 -c "import json; print([l['picture'] for l in map(json.loads,open('$KAIROS_DIR/frames/$today/frames.jsonl')) if l['kind']=='frame' and 'picture' in l][$1])"; }
# Where a project is in the list of them, "Other…" after the last.
row() { curl -s "$(cat "$KAIROS_DIR/frames-page")day/$today" | python3 -c "import json,sys; p=json.load(sys.stdin)['projects']; print(306+36*(p.index('$1') if '$1' in p else len(p)))"; }

rm -rf "$KAIROS_DIR"; today=$(date +%F)
python3 "$(dirname "$0")/demo.py" "$KAIROS_DIR" > /dev/null; python3 "$(dirname "$0")/frames.py" "$KAIROS_DIR"
echo '{"server":"http://127.0.0.1:9","token":"kd_test","username":"ada"}' > "$KAIROS_DIR/account.json"
Xvfb :9 -screen 0 1400x900x24 > /dev/null 2>&1 & sleep 1
eval "$(dbus-launch --sh-syntax)"; xfwm4 --compositor=off > /dev/null 2>&1 & sleep 1
# In a folder that is no project, or kairosd would take frames of the app itself.
bin="${RUNNER_TEMP:-/tmp}/frames-bin"; mkdir -p "$bin"; cp bin/* "$bin/"; "$bin/kairosd" 2> shots/kairosd-frames.log & d=$!; sleep 2; "$bin/kairos-app" & app=$!; sleep 3
w=$(xdotool search --onlyvisible --name "^Kairos$" | tail -1); xdotool windowsize $w 1120 740; sleep .5
first=$(nth 0) second=$(nth 1) third=$(nth 2) all=$(pictures)
click 570 34 1.5; shot frames
click 540 250; shot frames-picked; click 128 200; shot frames-sure; click 290 200; is "nothing goes before it is sure" "$(pictures)" $all
click 128 200; click 211 200 1.5
is "deletes the picture" "$(pictures)" $((all - 1)); is "tells the server" "$(wrote frame_deleted picture)" "$first"
click 540 250; click 192 265; shot frames-projects; click 100 "$(row ada/portfolio)"; shot frames-project; click 88 316 1.5; shot frames-moved
is "moves the next one" "$(wrote frame_project pictures to)" "$second ada/portfolio"
click 540 250; click 540 645; click 192 265; click 192 "$(row "")"; xdotool type "my drawing"; sleep .4; shot frames-other; click 88 364 1.5; shot frames-other-moved
is "and into a new project" "$(wrote frame_project to | tail -1)" "my drawing"
click 1026 90 1; shot frames-day-before; click 1026 90; click 1026 90 1; shot frames-oldest; click 1064 90; click 1064 90 1.2
click 90 362 1.6; shot frames-watch; xdotool key space; sleep .5; shot frames-paused; xdotool key Left Left; sleep .5; shot frames-back
click 640 708; shot frames-scrubbed
n=$(pictures); click 1034 708; shot frames-viewer-sure; click 1061 708 1.5; is "deletes the one it shows" "$(pictures)" $((n - 1)); shot frames-viewer-deleted
xdotool windowsize $w 860 440; sleep 1; shot small-viewer; xdotool key Escape; sleep .6; shot small
click 540 250; shot small-picked; xdotool mousemove --window $w 640 300 click --repeat 60 --delay 20 5; sleep .8; shot small-end
xdotool windowsize $w 1120 740; sleep .5; xdotool mousemove --window $w 640 300 click --repeat 60 --delay 20 4; sleep .5
xdotool key Tab Tab Tab Tab Return; sleep .3; xdotool key Down Down; sleep .5; shot frames-keys; xdotool key Return; sleep .5; shot frames-keys-chosen
kill $d; sleep 1; click 128 200; click 211 200 1.5; shot frames-trouble; is "says when it can't" "$(pictures)" $((n - 1))
kill -0 $app || failed=1
exit $failed
