# Opens the window and the panel, then clicks the real menu bar icon, taking a picture after each.
set -u
export KAIROS_DIR="$RUNNER_TEMP/demo"
shot() { screencapture -x "shots/$1.png"; }
bin/kairos-app & app=$!
sleep 5; shot window; echo "window: $(($(ps -o rss= -p $app) / 1024)) MB"; kill $app
bin/kairosd 2> shots/kairosd.log & d=$!
sleep 8; shot menubar
where=$(osascript -e 'tell application "System Events" to tell process "kairosd" to get {position, size} of menu bar item 1 of menu bar 1' 2>&1)
echo "icon: $where"
cat > "$RUNNER_TEMP/click.swift" <<'S'
import CoreGraphics
import Foundation
let p = CGPoint(x: Double(CommandLine.arguments[1])!, y: Double(CommandLine.arguments[2])!)
for t in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
    CGEvent(mouseEventSource: nil, mouseType: t, mouseCursorPosition: p, mouseButton: .left)!.post(tap: .cghidEventTap)
    usleep(120_000)
}
S
IFS=', ' read -r x y w h <<< "$where"
swift "$RUNNER_TEMP/click.swift" $((x + w / 2)) $((y + h / 2)); sleep 4; shot panel
open=$(pgrep -x kairos-app | wc -l)
swift "$RUNNER_TEMP/click.swift" 300 500; sleep 2; shot closed
left=$(pgrep -x kairos-app | wc -l)
kill $d
echo "open after the click: $open, after clicking elsewhere: $left"
[ "$open" -eq 1 ] && [ "$left" -eq 0 ]
