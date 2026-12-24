#!/usr/bin/env bash
# Runs every line of versions.txt. Usage: ci/all.sh <target> [lab flags]
set -u
target=$1
shift
exe=""
case "$target" in windows-*) exe=.exe ;; esac
failed=0
[ -z "${QUICK:-}" ] || set -- "$@" --quick
# In CI, outside the lab's checkout: Kairos takes anything inside a git repo for that project (hackclub/kairos).
work=work
if [ -n "${RUNNER_TEMP:-}" ]; then
  temp=$RUNNER_TEMP
  command -v cygpath > /dev/null && temp=$(cygpath -m "$RUNNER_TEMP")
  work=$temp/work
  # Downloads stay for the next line and out of the uploaded work folder.
  export LAB_TOOLS=$temp/tools
fi
# What the Linux VM sees on a Mac.
case "$target ${VERSIONS:-}" in macos-*ssh*) work=/tmp/lima/work LAB_TOOLS=/tmp/lima/tools ;; esac
export npm_config_cache="${LAB_TOOLS:-$work/tools}/.npm"
: > result.txt
# On macOS, which windows are on screen between runs (lab.yml sets WINDOWS).
# Returns 0 without it: Windows sources this script under -e.
windows() { [ -z "${WINDOWS:-}" ] || { echo "== $1"; ci/windows.sh "$WINDOWS"; } >> windows.txt 2>&1; }
# versions.txt comes in on fd 3: stdin stays the terminal, which the two-window runs read.
line=-1
while read -r harness version scenario <&3; do
  [ -z "$harness" ] && continue
  # ONLY in lab.yml picks some lines, for trying one thing.
  [ -n "${ONLY:-}" ] && ! grep -qE "$ONLY" <<< "$harness $version $scenario" && continue
  # lab.yml splits the lines over SHARDS jobs per system, every SHARDS-th line to each.
  line=$((line + 1))
  [ $((line % ${SHARDS:-1})) -eq "${SHARD:-0}" ] || continue
  windows "before $harness $version $scenario"
  # A run the lab itself couldn't finish (an app that never opened, a window that got no keys) says nothing about Kairos,
  # so it gets a second go. A run that finished and FAILs a check never does.
  for try in 1 2; do
    ok=1
    "./target/release/lab$exe" run "$harness" "$version" --kairosd "dist/$target/kairosd$exe" --scenario "${scenario:-basic}" --work "$work" --save saved "$@" > out.txt 2>&1 || ok=0
    if [ "$ok" = 1 ] || [ "$try" = 2 ] || grep -q '^FAIL' out.txt; then break; fi
    echo "RETRY $harness $version ${scenario:-basic}: $(grep '^lab: ' out.txt | grep -v 'run folder\|: a system dialog\|: confirming\|: in VS Code\|pressed Enter again' | tail -1 | cut -c 1-200)" | tee -a result.txt
    # What the first go showed, or nobody can tell later why it was needed.
    grep -v '^\s*$' out.txt | head -300 | sed 's/^/  | /' >> result.txt
  done
  [ "$ok" = 1 ] || failed=1
  # The screen or page a run gave up on is kept, indented, under its line.
  awk '/^(PASS|FAIL|SKIP|lab:|  )/ { print; s = /^lab: .*(Screen|Page):/; next } s { print "  | " $0 }' out.txt > part.txt
  if [ -s part.txt ]; then cat part.txt; else tail -20 out.txt | tee part.txt; fi
  cat part.txt >> result.txt
done 3< <(tr -d '\r' < "${VERSIONS:-versions.txt}")
windows "after the runs"
echo "$failed" > failed.txt
exit "$failed"
