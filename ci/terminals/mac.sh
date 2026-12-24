#!/bin/bash
# iTerm2's tabs before and after iTerm2 dies and comes back, as the kairosd in dist/old and the one in dist/new see them.
# Usage: mac.sh crash|update
set -u
cd "$(dirname "$0")/../.."
T=$RUNNER_TEMP
mkdir -p "$T/shots" "$T"/e2e/proj-{a,b,c,d}/.git
swiftc -O ci/terminals/keys.swift -o "$T/keys"
swiftc -O ci/windows.swift -o "$T/windows"
keys() { "$T/keys" "$@"; }
line() { keys type "$1"; sleep 0.5; keys key 36; }
cmd() { keys key "$1" cmd; }

install() {
  rm -rf /Applications/iTerm.app
  curl -fsSL -o "$T/iterm.zip" "https://iterm2.com/downloads/stable/iTerm2-$1.zip"
  ditto -xk "$T/iterm.zip" /Applications
  echo "iTerm2 $(defaults read /Applications/iTerm.app/Contents/Info CFBundleShortVersionString)"
}

# Focus outside a coding session is in the local log.
focus() { cat "$T/$1"/{events,local}-*.jsonl 2>/dev/null | jq -rs 'map(select(.kind == "focus")) | sort_by(.ts)[] | "\(.ts) \(.class) \(.project // "-")"'; }
last() { focus "$1" | tail -1 | cut -d' ' -f2-; }
failed=0
# check LABEL WANT: what each kairosd says the window in front is.
check() {
  sleep "${3:-9}"
  local old new
  old=$(last old) new=$(last new)
  printf 'CHECK %-58s want %-24s old %-24s new %s\n' "$1" "$2" "$old" "$new" | tee -a "$T/result.txt"
  [ "$new" = "$2" ] || failed=1
  n=$((${n:-0} + 1))
  screencapture -x "$T/shots/$(printf %02d $n).png" || true
}
tree() {
  echo "--- $1"
  ps -axo pid,ppid,tty,command | grep -i 'iterm\|opencode\|bash$\|zsh$\|login -' | grep -v 'grep\|mac.sh\|runner/work' | cut -c1-170
  "$T/windows" | head -4
}

case $1 in crash) install 3_7_7 ;; update) install "$OLD_ITERM" ;; esac
xattr -dr com.apple.quarantine /Applications/iTerm.app 2>/dev/null
defaults write com.googlecode.iterm2 SUEnableAutomaticChecks -bool false
defaults write com.googlecode.iterm2 SUHasLaunchedBefore -bool true
defaults write com.googlecode.iterm2 NoSyncTipsDisabled -bool true
defaults write com.googlecode.iterm2 PromptOnQuit -bool false
defaults write com.googlecode.iterm2 NSQuitAlwaysKeepsWindows -bool true

for k in old new; do KAIROS_DIR="$T/$k" "dist/$k/kairosd" > /dev/null 2>&1 & done
sleep 3
open /Applications/iTerm.app
sleep 10
tree "first start"
keys deny; keys deny
line "cd $T/e2e/proj-a && opencode"
sleep 12; keys deny
keys type x
check "tab 1, opencode" "agent_terminal proj-a"
cmd 17; sleep 3
line "cd $T/e2e/proj-b"
sleep 3; keys type x
check "tab 2, a shell" "terminal proj-b"
cmd 18; sleep 3; keys type x
check "back in tab 1" "agent_terminal proj-a"
tree "before iTerm2 dies"

if [ "$1" = crash ]; then pkill -9 -x iTerm2; else osascript -e 'tell application "iTerm" to quit' || pkill -x iTerm2; fi
sleep 4
tree "iTerm2 gone"
[ "$1" = crash ] || install 3_7_7
open /Applications/iTerm.app
sleep 15
tree "iTerm2 back"
keys deny; keys deny
screencapture -x "$T/shots/back.png"
# iTerm2 puts the tabs it brings back in a window of their own, next to a new one with a shell in the home folder.
tab() { keys key "$1" optcmd; sleep 1; [ -z "${2:-}" ] || cmd "$2"; sleep 3; keys type x; sleep 3; keys type x; }
tab 19 19; check "restored window, tab 2: opencode" "agent_terminal proj-a"
tab 19 18; check "restored window, tab 1: a shell" "terminal proj-b"
tab 18; check "new window: a shell in home" "other -"
tab 19 19; check "restored window, tab 2 again" "agent_terminal proj-a"
tab 18; keys key 51; keys key 51
cmd 17; sleep 3
line "cd $T/e2e/proj-c"
sleep 3; keys type x
check "new tab 3, a shell" "terminal proj-c"
keys key 51
line "opencode"
sleep 12; keys type x
check "new tab 3, opencode" "agent_terminal proj-c"
tree "a new tab"
cmd 45; sleep 3
line "cd $T/e2e/proj-d"
sleep 3; keys type x
check "new window, a shell" "terminal proj-d"
tree "a new window"
open -a TextEdit; sleep 3
check "another app" "other -"
for k in old new; do echo "--- focus events, $k"; focus $k; done
echo; cat "$T/result.txt"
exit "$failed"
