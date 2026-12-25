# Runs beside the VS Code server, which on a first connect is still downloading.
. "$HOME/.kairos-wsl/config"
cd "$HOME" || exit 0
server=
i=0
while [ -z "$server" ]; do
  for dir in $(ls -td .vscode-server*/bin/*/ .vscode-server*/cli/servers/*/server/ 2>/dev/null); do
    "./${dir}node" -e 0 2>/dev/null && server=$dir && break
  done
  [ -n "$server" ] && break
  i=$((i + 1))
  [ "$i" -lt 600 ] || exit 0
  sleep 1
done
# The plugin goes in here and not from Windows: a server already running has none of env.sh, and the plugin would ask
# for a key there.
data=${server%%/*}
if [ ! -f ".kairos-wsl/added$data" ] &&
  ! ls "$data/extensions" 2>/dev/null | grep -qiE '^(wakatime\.vscode-wakatime|hackatime\.hackatime-time-tracker)-'; then
  (for cli in "./${server}bin/code-server"*; do
    "$cli" --install-extension hackatime.hackatime-time-tracker && : > ".kairos-wsl/added$data"
  done </dev/null >/dev/null 2>&1 &)
fi
exec "./${server}node" .kairos-wsl/forward.js "$kairos" "$kairos_token"
