#!/bin/sh
# Builds babysit.app for iOS.
#
#   scripts/ios-bundle.sh sim                      # simulator, ad-hoc signed
#   scripts/ios-bundle.sh device IDENTITY PROFILE  # an iPhone or iPad
#
# sim: aarch64-apple-ios-sim; install with
#   xcrun simctl install booted target/ios/sim/babysit.app
#   xcrun simctl launch booted dev.yusukeshib.babysit.ios
# device: aarch64-apple-ios, signed with IDENTITY (an "Apple Development"
# certificate in the keychain, see `security find-identity -p codesigning`)
# and PROFILE (a .mobileprovision for dev.yusukeshib.babysit.ios that lists
# the device); install with
#   xcrun devicectl device install app --device <id> target/ios/device/babysit.app
#
# Set PROFILE=release for an optimized build (default: debug).
set -eu
cd "$(dirname "$0")/.."

kind=${1:-}
case "$kind" in
  sim) target=aarch64-apple-ios-sim platform=iPhoneSimulator ;;
  device)
    target=aarch64-apple-ios platform=iPhoneOS
    identity=${2:?device needs a signing identity}
    profile=${3:?device needs a provisioning profile}
    ;;
  *) echo "usage: $0 sim | device IDENTITY PROFILE" >&2; exit 2 ;;
esac

# Xcode, not the Command Line Tools: they have no iOS SDK.
if [ -z "${DEVELOPER_DIR:-}" ] && ! xcrun --sdk iphoneos --show-sdk-path >/dev/null 2>&1; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
export IPHONEOS_DEPLOYMENT_TARGET=15.0

build_profile=${PROFILE:-debug}
flag=
[ "$build_profile" = release ] && flag=--release
scripts/patch-deps.sh >/dev/null
cargo build -p babysit-app --target "$target" $flag

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
build=$(echo "$version" | awk -F. '{print $NF}')
app=target/ios/$kind/babysit.app
rm -rf "$app"
mkdir -p "$app"
cp "target/$target/$build_profile/babysit-app" "$app/babysit-app"
sed -e "s/@VERSION@/$version/" -e "s/@BUILD@/$build/" -e "s/@PLATFORM@/$platform/" \
  ios/Info.plist > "$app/Info.plist"
plutil -lint "$app/Info.plist" >/dev/null

if [ "$kind" = sim ]; then
  codesign --force --sign - "$app"
else
  cp "$profile" "$app/embedded.mobileprovision"
  entitlements=$(mktemp)
  trap 'rm -f "$entitlements"' EXIT
  security cms -D -i "$profile" > "$entitlements.full"
  /usr/libexec/PlistBuddy -x -c 'Print :Entitlements' "$entitlements.full" > "$entitlements"
  rm -f "$entitlements.full"
  # A wildcard profile (`TEAM.*`) signs this app as `TEAM.<bundle id>`.
  bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist")
  app_id=$(/usr/libexec/PlistBuddy -c 'Print :application-identifier' "$entitlements")
  case "$app_id" in
    *'*')
      app_id="${app_id%\*}$bundle_id"
      /usr/libexec/PlistBuddy -c "Set :application-identifier $app_id" "$entitlements"
      ;;
  esac
  case "$app_id" in
    *".$bundle_id") ;;
    *) echo "the profile is for $app_id, not $bundle_id" >&2; exit 1 ;;
  esac
  codesign --force --sign "$identity" --entitlements "$entitlements" "$app"
fi
echo "$app"
