cd "$HOME" || exit 1
for data in .vscode-server .vscode-server-insiders; do
  setup="$data/server-env-setup"
  if [ "$1" != plugin ] && [ -f "$setup" ]; then
    # Written in place, as theirs may be a link into their dotfiles.
    sed '/^# kairos: editor time in WSL$/d; /\.kairos-wsl\/env\.sh/d' "$setup" > .kairos-wsl/setup.new && cat .kairos-wsl/setup.new > "$setup"
    [ -s "$setup" ] || [ -L "$setup" ] || rm -f "$setup"
  fi
  # With a key of their own in this distro the plugin goes on working, so it stays.
  if [ -f ".kairos-wsl/added$data" ] && ! grep -qsE '^[[:space:]]*(api_key|apikey|api_key_vault_cmd)[[:space:]]*[=:]' .wakatime.cfg; then
    cli=$(ls -t "$data"/bin/*/bin/code-server* "$data"/cli/servers/*/server/bin/code-server* 2>/dev/null | head -n 1)
    [ -n "$cli" ] && "$cli" --uninstall-extension hackatime.hackatime-time-tracker </dev/null >/dev/null 2>&1 && rm -f ".kairos-wsl/added$data"
  fi
done
[ "$1" = plugin ] && exit 0
pid=$(cat .kairos-wsl/forward.pid 2>/dev/null)
[ -n "$pid" ] && grep -qs forward.js "/proc/$pid/cmdline" && kill "$pid"
rm -rf .kairos-wsl
