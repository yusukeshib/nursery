#!/bin/sh
# Builds nursery.app (release) so nursery opens from Finder, the Dock and
# Spotlight like any Mac app.
#
#   scripts/bundle.sh             # -> target/release/bundle/nursery.app
#   scripts/bundle.sh --install   # ... and replace ~/Applications/nursery.app
#
# NURSERY_VERSION sets CFBundleShortVersionString and NURSERY_BUILD_NUMBER
# sets CFBundleVersion (both default to the workspace version in Cargo.toml).
# The bundle gets an ad-hoc signature; scripts/release.sh re-signs it with a
# Developer ID for distribution.
#
# Started this way, the app gets launchd's minimal PATH; nursery then takes
# PATH from your login shell to find babysit (see adopt_login_shell_path).
set -eu
cd "$(dirname "$0")/.."

install=false
case "${1:-}" in
  --install) install=true ;;
  "") ;;
  *) echo "usage: scripts/bundle.sh [--install]" >&2; exit 2 ;;
esac

scripts/patch-deps.sh >/dev/null
cargo build --release --locked -p nursery

version=${NURSERY_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}
build_number=${NURSERY_BUILD_NUMBER:-$version}
app=target/release/bundle/nursery.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/nursery "$app/Contents/MacOS/nursery"
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>nursery</string>
  <key>CFBundleDisplayName</key><string>nursery</string>
  <key>CFBundleIdentifier</key><string>com.yusukeshib.nursery</string>
  <key>CFBundleExecutable</key><string>nursery</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$build_number</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>com.yusukeshib.nursery</string>
      <key>CFBundleURLSchemes</key><array><string>babysit</string></array>
    </dict>
  </array>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist" >/dev/null
# Ad-hoc signature: Apple silicon refuses to run unsigned binaries.
codesign --force --sign - "$app" >/dev/null 2>&1
echo "built $app ($version)"

if $install; then
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/nursery.app"
  cp -R "$app" "$HOME/Applications/nursery.app"
  echo "installed $HOME/Applications/nursery.app"
fi
