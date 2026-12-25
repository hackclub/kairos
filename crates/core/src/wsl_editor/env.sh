# Written by Kairos. VS Code runs this before its server starts in this distro.
# A missing file for `.` would end the shell that starts the server.
[ -r "$HOME/.kairos-wsl/config" ] || return 0
. "$HOME/.kairos-wsl/config"
kairos_on=
cfg="${WAKATIME_HOME:-$HOME}/.wakatime.cfg"
# VS Code waits for this file, so nothing in it may hang.
ask() { timeout 10 "$kairos" wsl-relay "$1" </dev/null >/dev/null 2>&1; }
has() { grep -qsE "^[[:space:]]*($1)[[:space:]]*[=:][[:space:]]*$2" "$cfg"; }
if [ ! -f "$kairos" ] && [ ! -f "${kairos%kairos.exe}kairosd.exe" ] && [ -d "${win}Windows" ]; then
  timeout 30 sh "$HOME/.kairos-wsl/remove.sh" </dev/null >/dev/null 2>&1
elif [ -z "$WSL_DISTRO_NAME" ]; then
  : # Reached over ssh, so not a window on this computer.
elif has proxy '[^[:space:]]'; then
  : # Their proxy would get the calls meant for this distro's localhost.
elif has 'api_key|apikey|api_key_vault_cmd' '[^[:space:]]'; then
  # A setup of their own goes through Kairos only when both ends are Hackatime, so it goes on getting every heartbeat.
  has api_url '.*hackatime\.hackclub\.com' && ask hackatime && kairos_on=1
else
  ask on
  case $? in
    0)
      kairos_on=1
      # The plugins ask for a key when the config has none.
      export WAKATIME_API_KEY="$token" HACKATIME_API_KEY="$token"
      ;;
    # Turned off: without a key the plugin Kairos added would only ask for one.
    3) timeout 30 sh "$HOME/.kairos-wsl/remove.sh" plugin </dev/null >/dev/null 2>&1 ;;
  esac
fi
if [ -n "$kairos_on" ]; then
  export WAKATIME_API_URL="http://127.0.0.1:@PORT@/$token/$WSL_DISTRO_NAME/wakatime/v1"
  (setsid sh "$HOME/.kairos-wsl/forward.sh" </dev/null >/dev/null 2>&1 &)
fi
unset kairos_on
