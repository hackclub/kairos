#!/bin/sh
# Installs Kairos for the current user: curl -fsSL https://kairos.hackclub.com/install.sh | sh
set -eu

server="${KAIROS_SERVER:-https://kairos.hackclub.com}"
server="${server%/}"

fail() {
    echo "Sorry, $1" >&2
    exit 1
}

if [ -n "${WSL_DISTRO_NAME:-}" ] || grep -qi microsoft /proc/version 2>/dev/null; then
    echo "Kairos tracks WSL from Windows. Run this in PowerShell:"
    echo "  irm $server/install.ps1 | iex"
    exit 0
fi

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64 | Linux-amd64) target=linux-x86_64 ;;
    Linux-aarch64 | Linux-arm64) target=linux-aarch64 ;;
    Darwin-arm64 | Darwin-aarch64) target=macos-aarch64 ;;
    Darwin-x86_64)
        target=macos-x86_64
        if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
            target=macos-aarch64
        fi
        ;;
    *) fail "Kairos does not have a download for $(uname -s) on $(uname -m) yet." ;;
esac

if command -v curl >/dev/null 2>&1; then
    # Compressed is less than half the download. A curl built without zlib refuses the flag.
    zip=""
    curl -V 2>/dev/null | grep -q libz && zip="--compressed"
    fetch() { curl -fsSL $zip "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -qO "$2" "$1"; }
else
    fail "this needs curl or wget to download Kairos, and neither is installed."
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
    fail "this needs sha256sum or shasum to check the download, and neither is installed."
fi

# Parses the pretty JSON (one key per line) kairos-release writes. Prints the version, or "<sha256> <size>".
manifest() {
    awk -v t="$2" -v f="$3" '
        { line = $0; gsub(/^[ \t]+|[ \t,]+$/, "", line) }
        line ~ /^"[^"]*": *\{$/ { k = line; sub(/^"/, "", k); sub(/": *\{$/, "", k); path[++d] = k; next }
        line ~ /^\}/ { d--; next }
        d == 0 && t == "" && line ~ /^"version":/ { v = line; sub(/^"version": *"/, "", v); sub(/"$/, "", v); print v; exit }
        d == 4 && path[1] == "targets" && path[2] == t && path[3] == "files" && path[4] == f {
            if (line ~ /^"sha256":/) { h = line; sub(/^"sha256": *"/, "", h); sub(/"$/, "", h) }
            if (line ~ /^"size":/) { s = line; sub(/^"size": */, "", s) }
        }
        END { if (h != "" && s != "") print h, s }
    ' "$1"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Looking up the latest Kairos..."
fetch "$server/download/latest/manifest.json" "$tmp/manifest.json" ||
    fail "Kairos could not reach $server. Check your internet connection and try again."
version="$(manifest "$tmp/manifest.json" "" "")"
case "$version" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) fail "the download list from $server looks broken. Try again in a few minutes." ;;
esac

echo "Downloading Kairos $version for $target..."
entry_cli="$(manifest "$tmp/manifest.json" "$target" "kairos")"
[ -n "$entry_cli" ] || fail "Kairos $version has no kairos for $target."
entry_daemon="$(manifest "$tmp/manifest.json" "$target" "kairosd")"
[ -n "$entry_daemon" ] || fail "Kairos $version has no kairosd for $target."

case "$target" in macos-*) app="Kairos.app.tar" ;; *) app="kairos-app" ;; esac
entry_app="$(manifest "$tmp/manifest.json" "$target" "$app")"
# A Linux device with no desktop has no use for the app. The same test as has_local_desktop in crates/cli.
if [ -z "${WAYLAND_DISPLAY:-}" ]; then
    case "$target-${DISPLAY:-}" in
        macos-* | linux-*-:*) ;;
        *) entry_app="" ;;
    esac
fi

fetch "$server/download/$version/$target/kairos" "$tmp/kairos" &
pid_cli=$!
fetch "$server/download/$version/$target/kairosd" "$tmp/kairosd" &
pid_daemon=$!
if [ -n "$entry_app" ]; then
    fetch "$server/download/$version/$target/$app" "$tmp/$app" 2>/dev/null &
    pid_app=$!
fi
wait "$pid_cli" || fail "kairos could not be downloaded. Try again in a few minutes."
wait "$pid_daemon" || fail "kairosd could not be downloaded. Try again in a few minutes."

for name in kairos kairosd; do
    if [ "$name" = kairos ]; then entry="$entry_cli"; else entry="$entry_daemon"; fi
    want="${entry% *}"
    size="${entry#* }"
    [ "$(wc -c <"$tmp/$name" | tr -d ' ')" = "$size" ] || fail "the downloaded $name is incomplete, so nothing was installed. Try again."
    [ "$(sha256 "$tmp/$name")" = "$want" ] || fail "the downloaded $name does not match its checksum, so nothing was installed."
    chmod +x "$tmp/$name"
done

# Kairos installs without the app if it didn't come whole, and gets it later by itself.
if [ -n "$entry_app" ]; then
    if wait "$pid_app" && [ "$(sha256 "$tmp/$app")" = "${entry_app% *}" ]; then
        chmod +x "$tmp/$app"
    else
        rm -f "$tmp/$app"
    fi
fi

# The script itself arrives on stdin (curl ... | sh), so install answers its questions from the terminal, or skips them.
if [ -t 1 ] && (: </dev/tty) 2>/dev/null; then
    "$tmp/kairos" install --server "$server" "$@" </dev/tty
else
    "$tmp/kairos" install --server "$server" "$@" </dev/null
fi
command -v kairos >/dev/null 2>&1 || echo "Open a new terminal to use the kairos command."
