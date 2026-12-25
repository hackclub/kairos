# Written by Kairos. VS Code runs this before its server starts in this distro.
# A missing file for `.` would end the shell that starts the server.
[ -r "$HOME/.kairos-wsl/config" ] || return 0
. "$HOME/.kairos-wsl/config"
kairos_on=
kairos_cfg="${WAKATIME_HOME:-$HOME}/.wakatime.cfg"
# VS Code waits for this file, so nothing in it may hang.
ask() { timeout 10 "$kairos" wsl-relay "$1" </dev/null >/dev/null 2>&1; }
has() { grep -qsE "^[[:space:]]*($1)[[:space:]]*[=:][[:space:]]*$2" "$kairos_cfg"; }
if [ ! -f "$kairos" ] && [ ! -f "${kairos%kairos.exe}kairosd.exe" ] && [ -d "${kairos_win}Windows" ]; then
  timeout 30 sh "$HOME/.kairos-wsl/remove.sh" </dev/null >/dev/null 2>&1
elif [ -z "$WSL_DISTRO_NAME" ]; then
  : # Reached over ssh, so not a window on this computer.
elif has proxy '[^[:space:]]'; then
  : # Their proxy would get the calls meant for this distro's localhost.
elif has 'api_key|apikey|api_key_vault_cmd' '[^[:space:]]'; then
  # A setup of their own goes through Kairos only when both ends are Hackatime, so it goes on getting every heartbeat.
  has api_url '.*hackatime\.hackclub\.com' && ask hackatime && kairos_on=1
elif [ -n "$WAKATIME_API_KEY$HACKATIME_API_KEY" ] && [ "$WAKATIME_API_KEY" != "$kairos_token" ]; then
  : # A key of their own, from their shell's setup.
else
  ask on
  case $? in
    # Turned off: without a key the plugin Kairos added would only ask for one.
    3) timeout 30 sh "$HOME/.kairos-wsl/remove.sh" plugin </dev/null >/dev/null 2>&1 ;;
    # Also when Kairos doesn't answer right now: the plugin keeps its heartbeats until it does, and doesn't ask for a key.
    *)
      kairos_on=1
      export WAKATIME_API_KEY="$kairos_token" HACKATIME_API_KEY="$kairos_token"
      ;;
  esac
fi
if [ -n "$kairos_on" ]; then
  export WAKATIME_API_URL="http://127.0.0.1:@PORT@/$kairos_token/$WSL_DISTRO_NAME/wakatime/v1"
  (setsid sh "$HOME/.kairos-wsl/forward.sh" </dev/null >/dev/null 2>&1 &)
fi
unset kairos_on kairos kairos_win kairos_token kairos_cfg
