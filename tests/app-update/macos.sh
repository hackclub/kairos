#!/bin/bash
# Installs, opens, updates, puts back and removes Kairos on a Mac that has none (a CI runner):
#   tests/app-update/build.sh OUT && tests/app-update/macos.sh OUT
# Pictures go to OUT/shots. It says what macOS's App Management made of every change to Kairos.app.
set -u
out=$(cd "$1" && pwd); repo=$(cd "$(dirname "$0")/../.." && pwd)
data="$HOME/Library/Application Support/Kairos"; bin="$data/bin"; bundle="$HOME/Applications/Kairos.app"; app="$bundle/Contents/MacOS/kairos-app"
log="$data/kairosd.log"; id=dev.obayy.kairos.app
[ ! -e "$bin/kairosd" ] && [ ! -e "$bundle" ] || { echo "Kairos is installed here"; exit 2; }
. "$repo/tests/app-update/lib.sh"
mkdir -p "$out/shots"; shot() { screencapture -x "$out/shots/$1.png"; }
started=$(date '+%Y-%m-%d %H:%M:%S')
asked() { log show --style compact --start "$started" --predicate 'process == "tccd" AND eventMessage CONTAINS "SystemPolicyAppBundles"' 2>/dev/null | grep -c SystemPolicyAppBundles; }
tcc() { echo "     App Management lines in the log after $1: $(asked)"; }
on_screen() { osascript -e 'tell application "System Events" to count windows of process "kairos-app"' 2>/dev/null || echo 0; }
processes() { ps -axo pid,etime,command | grep '[k]airos-app'; }

latest 0.1.66; sh "$repo/packaging/install.sh" --no-login; is "install of a two-file release" "$?/$(all)" 0/0.1.66/
latest 0.1.67; wait_for 60 0.1.67/0.1.67 all; is "the update brings the app" "$(all)" 0.1.67/0.1.67
is "its signature holds" "$(codesign --verify --strict --deep "$bundle" 2>&1)" ""; codesign -dv "$bundle" 2>&1 | grep -E 'Identifier|Signature|flags'
is "no quarantine" "$(xattr -r "$bundle" | grep -c quarantine)" 0; tcc "adding it"

found() { mdfind "kMDItemCFBundleIdentifier == $id"; }
SECONDS=0; wait_for 60 "$bundle" found; is "Spotlight finds it" "$(found)" "$bundle"; echo "     after $SECONDS seconds"
open "$bundle"; is "it opens" $? 0
sleep 4; is "one window" "$(windows)/$(on_screen)" 1/1; shot window; processes
echo "     in the Dock as: $(osascript -e 'tell application "System Events" to get name of every process whose background only is false' 2>&1)"

old=$(pgrep -x kairos-app); latest 0.1.68; wait_for 60 0.1.68/0.1.68 all; is "update with the window open" "$(all)" 0.1.68/0.1.68
sleep 8; is "the window stays" "$(pgrep -x kairos-app)/$(on_screen)" "${old:-none}/1"; shot window-after-update; tcc "replacing it while open"
open -b $id; sleep 4; new=$(pgrep -x kairos-app); is "opening Kairos closes it and opens the new one" "$([ "$new" != "$old" ] && ps -o comm= -p "${new:-0}")" "$app"; shot window-new
for how in "-b $id" "$bundle"; do open $how; sleep 4; is "once more leaves that one" "$(pgrep -x kairos-app)/$(on_screen)" "$new/1"; done; processes
is "its signature holds" "$(codesign --verify --strict --deep "$bundle" 2>&1)" ""; pkill -x kairos-app
is "nothing is left over" "$(ls "$bin" | grep -c old)" 0

latest 0.1.69; wait_for 60 0.1.69/0.1.69 all; is "a broken update goes in" "$(all)" 0.1.69/0.1.69
wait_for 150 0.1.68/0.1.68 all; is "and all three come back" "$(all)" 0.1.68/0.1.68; tcc "putting it back"
is "the app that came back is whole" "$(codesign --verify --strict --deep "$bundle" 2>&1)" ""; open -b $id; sleep 4; is "and opens" "$(windows)/$(on_screen)" 1/1; pkill -x kairos-app

# PROBE
dock() { screencapture -x -R0,700,1024,68 "$out/shots/$1.png"; }
sleep 2; dock dock-before
events() { grep -oE "aevt[^ ,{}]{0,3}|'?(rapp|oapp|odoc|actv)'?" "$1" | uniq -c | xargs; }
for how in "-b $id" "$bundle"; do
  AEDebugReceives=1 "$app" panel 760 0 30 24 2> "$out/ae-panel.log" & panel=$!
  for i in $(seq 25); do dock "dock-$i" & sleep .04; done; wait $(jobs -p | grep -vE "^($web|$panel)$"); lsappinfo info $panel | head -12
  before=$(wc -c < "$out/ae-panel.log"); open $how; sleep 3; echo "PROBE panel, open $how: $(processes | xargs)"; tail -c +$((before + 1)) "$out/ae-panel.log" | head -60; pkill -x kairos-app; sleep 2
done
AEDebugReceives=1 "$app" 2> "$out/ae-window.log" & sleep 5; lsappinfo info $! | head -12; before=$(wc -c < "$out/ae-window.log"); open -b $id
for i in $(seq 30); do pgrep -x kairos-app | wc -l; sleep .1; done | uniq -c | xargs echo "PROBE window started by itself:"; tail -c +$((before + 1)) "$out/ae-window.log" | head -60; pkill -x kairos-app; sleep 2
md5 -r "$out"/shots/dock-*.png | awk '{print $1}' | sort | uniq -c

latest 0.1.68; mkdir -p "$out/trash"; mv "$bundle" "$out/trash/"; pkill -x kairosd; sleep 30; is "an app moved to the Trash stays there" "$(all)" 0.1.68/
"$bin/kairos" update; is "until kairos update" "$(all)" 0.1.68/0.1.68
"$bin/kairos" doctor | grep -E '^kairos'
open -b $id; sleep 3; "$bin/kairos" uninstall; sleep 1; is "uninstall removes everything" "$(windows)/$(ls -d "$bundle" "$bin" 2>/dev/null)" 0/; tcc "removing it"

mkdir -p "$bundle/Contents"; echo '<string>com.example.other</string>' > "$bundle/Contents/Info.plist"
sh "$repo/packaging/install.sh" --no-login > "$out/install.log" 2>&1; is "another Kairos.app is left alone" "$?/$(cat "$bundle/Contents/Info.plist")" "0/<string>com.example.other</string>"
"$bin/kairos" uninstall > /dev/null; is "also by uninstall" "$(ls "$bundle/Contents")" Info.plist; rm -rf "$bundle"
sh "$repo/packaging/install.sh" --no-login > "$out/install.log" 2>&1; is "install of a three-file release" "$?/$(all)" 0/0.1.68/0.1.68
"$bin/kairos" install --no-login > /dev/null 2>&1; is "running kairos install again keeps the app" "$(all)" 0.1.68/0.1.68
grep -v 'wakatime-cli' "$log" | tail -40 > "$out/kairosd.log"; "$bin/kairos" uninstall > /dev/null; is "and out again" "$(ls -d "$bundle" "$bin" 2>/dev/null)" ""
log show --style compact --start "$started" --predicate 'process == "tccd" AND eventMessage CONTAINS "SystemPolicyAppBundles"' > "$out/tcc.log" 2>/dev/null
[ $bad = 0 ] || tail -40 "$out/kairosd.log"
exit $bad
