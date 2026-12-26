#!/bin/sh
# Signs the Mac binaries in $1, and the Kairos.app macos-app.sh made there, with Kairos's own certificate. macOS ties a
# person's answer to its folder questions to the signature, and with the linker's ad-hoc one every update was a new program
# it asked about again.
# MACOS_SIGN_P12 is the certificate and its key (base64 PKCS#12), MACOS_SIGN_PASSWORD the password.
set -eu
dir=$1
# A different certificate makes every Mac ask again, once.
cert=D974E32D97C6783227CFECC6421F36813EF4B0CE
: "${MACOS_SIGN_P12:?}" "${MACOS_SIGN_PASSWORD:?}"
tmp=$(mktemp -d)
kc="$tmp/sign.keychain-db"
pass=$(openssl rand -hex 16)
printf '%s' "$MACOS_SIGN_P12" | base64 --decode > "$tmp/sign.p12"
security create-keychain -p "$pass" "$kc"
security set-keychain-settings -lut 1800 "$kc"
security unlock-keychain -p "$pass" "$kc"
security import "$tmp/sign.p12" -k "$kc" -P "$MACOS_SIGN_PASSWORD" -T /usr/bin/codesign >/dev/null
rm -f "$tmp/sign.p12"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$pass" "$kc" >/dev/null
security list-keychains -d user -s "$kc" $(security list-keychains -d user | tr -d '"')
for pair in kairos:kairos kairosd:kairosd Kairos.app:app; do
    f="$dir/${pair%%:*}"
    id="dev.obayy.kairos.${pair#*:}"
    [ -e "$f" ] || [ "${pair#*:}" != app ] || continue
    codesign --force --sign "$cert" --keychain "$kc" --identifier "$id" --timestamp=none "$f"
    codesign --verify --strict "$f"
    want="identifier \"$id\" and certificate root = H\"$(echo "$cert" | tr 'A-F' 'a-f')\""
    got=$(codesign -d -r- "$f" 2>&1 | sed -n 's/^designated => //p')
    if [ "$got" != "$want" ]; then
        echo "$f: designated requirement is $got, want $want"
        exit 1
    fi
done
security list-keychains -d user -s $(security list-keychains -d user | tr -d '"' | grep -v "$kc")
security delete-keychain "$kc"
rm -rf "$tmp"
