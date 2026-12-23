#!/usr/bin/env bash
#   tests/linux-desktops/run.sh [x11 | x11-late | sway | sway-restart | dbus | labwc | wayfire | cosmic | all]
# Needs docker and cargo.
set -euo pipefail
cd "$(dirname "$0")/../.."

image=${KAIROS_DESKTOP_IMAGE:-kairos-desktops}
scenarios=${1:-all}
[ "$scenarios" = all ] && scenarios="x11 x11-late sway sway-restart dbus labwc wayfire cosmic"

# Debian has none of the desktops below.
image_for() {
  case $1 in labwc | wayfire | cosmic) echo "$image-arch" ;; *) echo "$image" ;; esac
}
for s in $scenarios; do
  i=$(image_for "$s")
  file=Dockerfile
  [ "$i" = "$image" ] || file=Dockerfile.arch
  docker image inspect "$i" >/dev/null 2>&1 || docker build -q -t "$i" -f "tests/linux-desktops/$file" tests/linux-desktops
done

bin=$(cargo --color never test -p kairos-agent --no-run 2>&1 | sed -n 's/^ *Executable unittests src\/main.rs (\(.*\))$/\1/p')
[ -x "$bin" ] || { echo "test binary not found" >&2; exit 1; }
bin=$(realpath "$bin")
cargo build -q -p kairos-agent
daemon=$(realpath "${CARGO_TARGET_DIR:-target}/debug/kairosd")
[ -x "$daemon" ] || { echo "kairosd not found" >&2; exit 1; }

status=0
for s in $scenarios; do
  echo "== $s"
  # x11.sh runs a window in a pid namespace of its own.
  docker run --rm --name "kairos-desktop-$s" --network none --memory 1g --cpus 2 --cap-add SYS_ADMIN \
    -v "$bin:/kairosd-test:ro" -v "$daemon:/kairosd:ro" -v "$PWD:/repo:ro" "$(image_for "$s")" bash "/repo/tests/linux-desktops/$s.sh" || status=1
done
exit $status
