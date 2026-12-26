#!/bin/bash
# The same as macos.sh for a Linux desktop with no Kairos. Needs DISPLAY or WAYLAND_DISPLAY.
set -u
out=$(cd "$1" && pwd); repo=$(cd "$(dirname "$0")/../.." && pwd)
bin="$HOME/.local/bin"; app="$bin/kairos-app"; entry="${XDG_DATA_HOME:-$HOME/.local/share}/applications/kairos.desktop"
[ ! -e "$bin/kairosd" ] || { echo "Kairos is installed here"; exit 2; }
. "$repo/tests/app-update/lib.sh"

latest 0.1.66; sh "$repo/packaging/install.sh" --no-login; is "install of a two-file release" "$?/$(all)" 0/0.1.66/
latest 0.1.67; wait_for 60 0.1.67/0.1.67 all; is "the update brings the app" "$(all)" 0.1.67/0.1.67
wait_for 5 "Exec=\"$app\"" grep ^Exec "$entry"; is "it is in the app menu" "$(grep ^Exec "$entry")" "Exec=\"$app\""
"$app" & old=$!; sleep 3; is "it opens" "$(windows)" 1
latest 0.1.68; wait_for 60 0.1.68/0.1.68 all; is "update with the window open" "$(all)" 0.1.68/0.1.68
sleep 8; is "the window stays" "$(kill -0 $old && windows)" 1; kill $old
latest 0.1.69; wait_for 60 0.1.69/0.1.69 all; is "a broken update goes in" "$(all)" 0.1.69/0.1.69
wait_for 150 0.1.68/0.1.68 all; is "and all three come back" "$(all)" 0.1.68/0.1.68
"$app" & sleep 3; is "and it opens" "$(windows)" 1
"$bin/kairos" doctor | grep -E '^kairos'
"$bin/kairos" uninstall; sleep 1; is "uninstall removes everything" "$(windows)/$(ls "$app" "$bin/kairos" "$bin/kairosd" "$entry" 2>/dev/null)" 0/
exit $bad
