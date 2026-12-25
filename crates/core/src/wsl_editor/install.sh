kairos=$(wslpath -u "$1") || exit 1
kairos_win=$(wslpath -u 'C:\') || exit 1
cd "$HOME" || exit 1
mkdir -p .kairos-wsl && chmod 700 .kairos-wsl || exit 1
put() { cat > ".kairos-wsl/$1.new" && mv -f ".kairos-wsl/$1.new" ".kairos-wsl/$1"; }
q() { printf "'"; printf %s "$1" | sed "s/'/'\\\\''/g"; printf "'"; }
printf 'kairos=%s\nkairos_win=%s\nkairos_token=%s\n' "$(q "$kairos")" "$(q "$kairos_win")" "$(q "$2")" | put config || exit 1
put env.sh <<'KAIROS_FILE' || exit 1
@ENV@
KAIROS_FILE
put forward.sh <<'KAIROS_FILE' || exit 1
@FORWARD_SH@
KAIROS_FILE
put forward.js <<'KAIROS_FILE' || exit 1
@FORWARD_JS@
KAIROS_FILE
put remove.sh <<'KAIROS_FILE' || exit 1
@REMOVE@
KAIROS_FILE
for data in .vscode-server .vscode-server-insiders; do
  [ -d "$data" ] || continue
  setup="$data/server-env-setup"
  grep -qF .kairos-wsl/env.sh "$setup" 2>/dev/null && continue
  # VS Code's folder is new, so the plugin Kairos added went with the old one.
  [ -e "$setup" ] || rm -f ".kairos-wsl/added$data"
  [ -s "$setup" ] && [ -n "$(tail -c 1 "$setup")" ] && echo >> "$setup"
  printf '%s\n' '# kairos: editor time in WSL' '[ -f "$HOME/.kairos-wsl/env.sh" ] && . "$HOME/.kairos-wsl/env.sh"' >> "$setup" || exit 1
done
