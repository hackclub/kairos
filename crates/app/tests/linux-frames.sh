# Looks at made-up frames on a virtual screen, deletes one, moves one and checks what kairosd wrote.
set -u
export DISPLAY=:9 TZ=Etc/GMT-11 KAIROS_SERVER=http://127.0.0.1:9 KAIROS_DIR="${RUNNER_TEMP:-/tmp}/demo-frames" XDG_CURRENT_DESKTOP=XFCE
unset WAYLAND_DISPLAY; mkdir -p shots; failed=0
trap 'kill $(jobs -p) 2> /dev/null' EXIT
is() { echo "$1: $2"; [ "$2" = "$3" ] || { echo "  expected $3"; failed=1; }; }
shot() { import -window $w "shots/$1.png"; }
click() { xdotool mousemove --window $w $1 $2; sleep .15; xdotool click 1; sleep "${3:-.6}"; }
kept() { python3 "$(dirname "$0")/kept.py" "$KAIROS_DIR" "$@"; }
# How far down a project is in the list of them.
row() { echo $((306 + 36 * $(kept row "$1"))); }

rm -rf "$KAIROS_DIR"
python3 "$(dirname "$0")/demo.py" "$KAIROS_DIR" > /dev/null; python3 "$(dirname "$0")/frames.py" "$KAIROS_DIR"
echo '{"server":"http://127.0.0.1:9","token":"kd_test","username":"ada"}' > "$KAIROS_DIR/account.json"
Xvfb :9 -screen 0 1400x900x24 > /dev/null 2>&1 & sleep 1
eval "$(dbus-launch --sh-syntax)"; xfwm4 --compositor=off > /dev/null 2>&1 & sleep 1
# In a folder that is no project, or kairosd would take frames of the app itself.
bin="${RUNNER_TEMP:-/tmp}/frames-bin"; mkdir -p "$bin"; cp bin/* "$bin/"; "$bin/kairosd" 2> shots/kairosd-frames.log & d=$!; sleep 2; "$bin/kairos-app" & app=$!; sleep 3
w=$(xdotool search --onlyvisible --name "^Kairos$" | tail -1); xdotool windowsize $w 1120 740; sleep .5
first=$(kept nth 0) second=$(kept nth 1) third=$(kept nth 2) fourth=$(kept nth 3) fifth=$(kept nth 4) all=$(kept pictures)
click 570 34 1.5; shot frames
click 540 250; shot frames-picked; click 128 200; shot frames-sure; click 290 200; is "nothing goes before it is sure" "$(kept pictures)" $all
click 128 200; click 211 200 1.5
is "deletes the picture" "$(kept pictures)" $((all - 1)); is "tells the server" "$(kept wrote frame_deleted picture)" "$first"
click 540 250; click 192 265; shot frames-projects; click 100 "$(row ada/portfolio)"; shot frames-project; click 88 316 1.5; shot frames-moved
is "moves the next one" "$(kept wrote frame_project pictures to)" "$second ada/portfolio"
click 540 250; click 540 645; click 192 265; click 192 "$(row "")"; xdotool type "my drawing"; sleep .4; shot frames-other; click 88 364 1.5; shot frames-other-moved
is "and into a new project" "$(kept wrote frame_project to)" "my drawing"
click 1026 90 1; shot frames-day-before; click 1026 90; click 1026 90 1; shot frames-oldest; click 1064 90; click 1064 90 1.2
xdotool mousemove --window $w 751 500; sleep .2; xdotool click --repeat 2 --delay 120 1; sleep 1; shot frames-double-click; click 1034 708; click 1061 708 1.5
is "a double click opens that one" "$(kept wrote frame_deleted picture)" "$fourth"; click 1062 28
click 542 500; click 62 200 1; shot frames-view; click 170 708; click 1034 708; click 1061 708 1.5
is "View opens the picked one, and it steps to the next" "$(kept wrote frame_deleted picture)" "$fifth"; click 1062 28; shot frames-closed; click 542 500
click 90 362 1.6; shot frames-watch; xdotool key space; sleep .5; shot frames-paused; xdotool key Left Left; sleep .5; shot frames-back
click 640 708; shot frames-scrubbed
n=$(kept pictures); click 1034 708; shot frames-viewer-sure; click 1061 708 1.5; is "deletes the one it shows" "$(kept pictures)" $((n - 1)); shot frames-viewer-deleted
xdotool windowsize $w 860 440; sleep 1; shot small-viewer; xdotool key Escape; sleep .6; shot small
click 540 250; shot small-picked; xdotool mousemove --window $w 640 300 click --repeat 60 --delay 20 5; sleep .8; shot small-end
xdotool windowsize $w 1120 740; sleep .5; xdotool mousemove --window $w 640 300 click --repeat 60 --delay 20 4; sleep .5
xdotool key Tab Tab Tab Tab Return; sleep .3; xdotool key Down Down; sleep .5; shot frames-keys; xdotool key Return; sleep .5; shot frames-keys-chosen
kill $d; sleep 1; click 128 200; click 211 200 1.5; shot frames-trouble; is "says when it can't" "$(kept pictures)" $((n - 1))
kill -0 $app || failed=1; kill $app; sleep .5; "$bin/kairosd" 2>> shots/kairosd-frames.log & sleep 2; "$bin/kairos-app" & app=$!; sleep 3
w=$(xdotool search --onlyvisible --name "^Kairos$" | tail -1); shot tab-before; timeout 10 "$bin/kairos-app" frames; is "a second start asks the open window" "$?" 0; sleep 1.5; shot tab-after
kill -0 $app || failed=1
exit $failed
