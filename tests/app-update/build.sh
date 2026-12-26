#!/bin/bash
# Builds what macos.sh, windows.ps1 and linux.sh update between, for the system it runs on:
#   tests/app-update/build.sh OUT
# 0.1.66 is the real tag, from before the app. 0.1.67 and 0.1.68 are this checkout. The kairosd of 0.1.69 answers --version
# and then ends, so it has to be put back. All trust a key made here and look for updates every few seconds.
set -eu
out=$(mkdir -p "$1" && cd "$1" && pwd)
repo=$(cd "$(dirname "$0")/../.." && pwd)
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=macos-aarch64 ;;
    Darwin-*) target=macos-x86_64 ;;
    Linux-x86_64) target=linux-x86_64 ;;
    Linux-*) target=linux-aarch64 ;;
    *) target=windows-x86_64 ;;
esac
ext=""; [ $target != windows-x86_64 ] || ext=.exe
KAIROS_SIGNING_KEY=$(openssl rand -base64 32); export KAIROS_SIGNING_KEY
export CARGO_TARGET_DIR="$out/target" CARGO_PROFILE_DEV_DEBUG=0
src="$out/src"
swap() { perl -pi -e "$1" "$2"; }

# release SOURCE VERSION [broken]
release() {
    local v=$2 dist="$out/site/download/$2" dir="$out/site/download/$2/$target"
    rm -rf "$src"; mkdir -p "$src" "$dir"
    git -C "$repo" archive "$1" | tar -xf - -C "$src"
    swap "s#\"L0WyV4HaTE6v2Ey0dGMbi2J/yBB0vH2HE4/tb5CZhhg=\"#\"$pub\"#" "$src/crates/core/src/update.rs"
    swap 's/^(const FIRST: Duration = ).*/$1Duration::from_secs(5);/; s/^(const EVERY: Duration = ).*/$1Duration::from_secs(8);/; s/^(const RETRY: Duration = ).*/$1Duration::from_secs(4);/' "$src/crates/agent/src/update.rs"
    for f in Cargo.toml crates/server/Cargo.toml crates/app/Cargo.toml; do
        [ ! -f "$src/$f" ] || swap "s/^version = \"0\.1\.66\"/version = \"$v\"/" "$src/$f"
    done
    if [ "${3:-}" = broken ]; then
        swap 's/^(    if std::env::args\(\)\.nth\(1\)\.as_deref\(\) == Some\("--watch-update"\) \{)/    if true { std::process::exit(1); }\n$1/' "$src/crates/agent/src/main.rs"
        grep -q 'if true { std::process::exit(1); }' "$src/crates/agent/src/main.rs"
    fi
    (cd "$src" && cargo build -p kairos-cli -p kairos-agent)
    cp "$out/target/debug/kairos$ext" "$out/target/debug/kairosd$ext" "$dir/"
    if [ -d "$src/crates/app" ]; then
        (cd "$src" && CARGO_TARGET_DIR="$out/target-app" cargo build --manifest-path crates/app/Cargo.toml)
        cp "$out/target-app/debug/kairos-app$ext" "$dir/"
        tool="$out/kairos-release$ext"
    else
        tool="$out/kairos-release-old$ext"
    fi
    if [ "${target%%-*}" = macos ]; then
        [ ! -f "$dir/kairos-app" ] || sh "$src/packaging/macos-app.sh" bundle "$dir"
        if [ -n "${MACOS_SIGN_P12:-}" ]; then
            sh "$repo/packaging/macos-sign.sh" "$dir"
        elif [ -d "$dir/Kairos.app" ]; then
            codesign --force --sign - --identifier dev.obayy.kairos.app "$dir/Kairos.app"
        fi
        [ ! -d "$dir/Kairos.app" ] || sh "$src/packaging/macos-app.sh" archive "$dir"
    fi
    "$tool" sign --dist "$dist" --version "$v"
}

rm -rf "$out/site"
(cd "$repo" && cargo build -p kairos-release) && cp "$out/target/debug/kairos-release$ext" "$out/kairos-release$ext"
# Only the tool of that time signs a release without the app.
rm -rf "$src"; mkdir -p "$src"; git -C "$repo" archive v0.1.66 | tar -xf - -C "$src"
(cd "$src" && cargo build -p kairos-release) && cp "$out/target/debug/kairos-release$ext" "$out/kairos-release-old$ext"
pub=$("$out/kairos-release$ext" pubkey | tr -d '\r')
release v0.1.66 0.1.66
release HEAD 0.1.67
release HEAD 0.1.68
release HEAD 0.1.69 broken
rm -rf "$src"
ls -l "$out"/site/download/*/$target
