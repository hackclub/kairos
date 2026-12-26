# Shared by macos.sh and linux.sh. $out is what build.sh was given.
export KAIROS_SERVER=http://127.0.0.1:8099
# systemd and launchd start kairosd without that variable. $data is where Kairos keeps its data.
mkdir -p "$data"; echo "{\"server\":\"$KAIROS_SERVER\",\"token\":\"kd_test\",\"username\":\"ada\"}" > "$data/account.json"
bad=0
is() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; bad=1; fi; }
latest() { mkdir -p "$out/site/download/latest"; cp "$out/site/download/$1/manifest.json" "$out/site/download/$1/manifest.json.sig" "$out/site/download/latest/"; }
version() { "$1" --version 2>/dev/null | cut -d ' ' -f 2; }
# kairos/kairosd/kairos-app, empty for one that isn't there.
all() { echo "$(version "$bin/kairosd")/$(version "$app")"; }
# wait_for SECONDS WANT COMMAND..: until it says WANT
wait_for() { local n=$(($1 * 4)) want=$2; shift 2; while [ "$("$@")" != "$want" ] && [ $n -gt 0 ]; do sleep .25; n=$((n - 1)); done; }
windows() { pgrep -x kairos-app | wc -l | tr -d ' '; }
python3 -m http.server 8099 --bind 127.0.0.1 --directory "$out/site" > "$out/web.log" 2>&1 & web=$!
trap 'kill $web' EXIT
until curl -s -o /dev/null $KAIROS_SERVER/; do sleep .2; done
