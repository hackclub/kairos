#!/bin/sh
# Makes the Mac app from the kairos-app program in $2, a folder like dist/macos-aarch64:
#   macos-app.sh bundle DIR    kairos-app -> Kairos.app
#   macos-app.sh archive DIR   Kairos.app -> Kairos.app.tar, the release file
# macos-sign.sh signs Kairos.app in between: changing anything in it later breaks the signature.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
app="$2/Kairos.app"
case "$1" in
bundle)
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../crates/app/Cargo.toml")
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    mv "$2/kairos-app" "$app/Contents/MacOS/kairos-app"
    cp "$here/icons/Kairos.icns" "$app/Contents/Resources/"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key><string>dev.obayy.kairos.app</string>
	<key>CFBundleName</key><string>Kairos</string>
	<key>CFBundleDisplayName</key><string>Kairos</string>
	<key>CFBundleExecutable</key><string>kairos-app</string>
	<key>CFBundleIconFile</key><string>Kairos</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>12.0</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
	<key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
    ;;
archive)
    # Without these, tar adds a ._ file for every extended attribute, which would end up inside the signed app.
    COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata --format ustar -C "$2" -cf "$app.tar" Kairos.app
    rm -rf "$app"
    ;;
*)
    echo "usage: $0 bundle|archive DIR" >&2
    exit 2
    ;;
esac
