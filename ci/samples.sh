#!/usr/bin/env bash
# Puts the sessions a nightly saved into saved/, where kairos-core's lab_samples test reads them.
# Usage: ci/samples.sh [run id], the newest finished nightly without one.
set -eu
cd "$(dirname "$0")/.."
case $(uname) in Darwin) target=macos-aarch64 ;; *) target=linux-x86_64 ;; esac
run=${1:-$(gh run list -R hackclub/kairos --workflow lab-nightly.yml --status completed --limit 1 --json databaseId --jq '.[0].databaseId')}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh run download "$run" -R hackclub/kairos -p "samples-$target-*" -D "$tmp"
rm -rf saved
mkdir saved
for d in "$tmp"/*/; do cp -R "$d". saved/; done
echo "$(find saved -name run.json | wc -l | tr -d ' ') sessions from run $run"
