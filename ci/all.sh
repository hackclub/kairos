#!/usr/bin/env bash
# Runs every line of versions.txt. Usage: ci/all.sh <target> [lab flags]
set -u
target=$1
shift
exe=""
case "$target" in windows-*) exe=.exe ;; esac
failed=0
# In CI, outside the lab's checkout: Kairos takes anything inside a git repo for that project (hackclub/kairos).
work=work
if [ -n "${RUNNER_TEMP:-}" ]; then
  work=$RUNNER_TEMP/work
  command -v cygpath > /dev/null && work=$(cygpath -m "$RUNNER_TEMP")/work
fi
# Inside work/tools, so each run's downloads go away with it.
export npm_config_cache="$work/tools/.npm"
: > result.txt
# On macOS, which windows are on screen between runs (lab.yml sets WINDOWS).
# Returns 0 without it: Windows sources this script under -e.
windows() { [ -z "${WINDOWS:-}" ] || { echo "== $1"; ci/windows.sh "$WINDOWS"; } >> windows.txt 2>&1; }
# versions.txt comes in on fd 3: stdin stays the terminal, which the two-window runs read.
while read -r harness version scenario <&3; do
  [ -z "$harness" ] && continue
  # ONLY in lab.yml picks some lines, for trying one thing.
  [ -n "${ONLY:-}" ] && ! grep -qE "$ONLY" <<< "$harness $version $scenario" && continue
  windows "before $harness $version $scenario"
  "./target/release/lab$exe" run "$harness" "$version" --kairosd "dist/$target/kairosd$exe" --scenario "${scenario:-basic}" --work "$work" "$@" > out.txt 2>&1 || failed=1
  # The screen or page a run gave up on is kept, indented, under its line.
  awk '/^(PASS|FAIL|SKIP|lab:|  )/ { print; s = /^lab: .*(Screen|Page):/; next } s { print "  | " $0 }' out.txt > part.txt
  if [ -s part.txt ]; then cat part.txt; else tail -20 out.txt | tee part.txt; fi
  cat part.txt >> result.txt
  rm -rf "$work/tools"
done 3< <(tr -d '\r' < "${VERSIONS:-versions.txt}")
windows "after the runs"
echo "$failed" > failed.txt
exit "$failed"
