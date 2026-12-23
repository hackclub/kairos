# The checks every desktop without its own backend goes through, once WAYLAND_DISPLAY is up. TYPE presses a key in the
# window in front, BACKEND is what Kairos should pick.
check supervisor_selects_the_desktops_backends "KAIROS_EXPECT_BACKENDS=$BACKEND,ext-idle-notify"
check toplevel_focus_follows_windows_of_the_same_program
check toplevel_window_of_an_unknown_program
check toplevel_terminal_is_learned_by_typing "KAIROS_TYPE=$TYPE"
check toplevel_xwayland_windows

# The daemon as it runs for someone who opens a terminal in their project.
mkdir -p /tmp/work/app
git -C /tmp/work/app init -q
export KAIROS_DIR=/tmp/kairos
/kairosd >/tmp/kairosd.log 2>&1 &
sleep 5
foot -D /tmp/work/app bash >/dev/null 2>&1 &
wait_for sh -c 'cat /tmp/kairos/*.jsonl | grep "\"kind\":\"focus\"" | grep "\"class\":\"terminal\"" | grep -q "\"project\":\"app\""' || {
  cat /tmp/kairosd.log /tmp/kairos/*.jsonl
  exit 1
}
echo "ok   kairosd records the terminal and its project"
