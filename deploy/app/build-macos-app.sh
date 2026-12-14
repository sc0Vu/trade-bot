#!/bin/sh
# Builds TradeBot.app around a built `trade-bot` binary, one arch or
# universal (macOS only: sips, iconutil, codesign, ditto).
#
#   deploy/app/build-macos-app.sh <binary> <version> <out.zip>
#
# Run from the repository root. The bundle: Contents/MacOS/TradeBot =
# launch.sh, Contents/MacOS/trade-bot = the binary, Contents/Resources =
# icon, strategies/, config/examples/. Signed ad hoc only (no Apple
# developer identity): a downloaded copy needs "Open Anyway" once.
set -eu
bin=$1
version=$2
out=$3

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/TradeBot.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/config"

sed "s/@VERSION@/$version/g" deploy/app/Info.plist >"$app/Contents/Info.plist"
cp deploy/app/launch.sh "$app/Contents/MacOS/TradeBot"
cp "$bin" "$app/Contents/MacOS/trade-bot"
chmod 755 "$app/Contents/MacOS/TradeBot" "$app/Contents/MacOS/trade-bot"
cp -R strategies "$app/Contents/Resources/"
cp -R config/examples "$app/Contents/Resources/config/"

icons="$work/AppIcon.iconset"
mkdir "$icons"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" crates/api/src/icon-512.png --out "$icons/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  if [ "$double" -le 512 ]; then
    sips -z "$double" "$double" crates/api/src/icon-512.png --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
  fi
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/AppIcon.icns"

# The binary first (a lipo'd universal one carries no bundle signature),
# then the bundle around it.
codesign --force --sign - "$app/Contents/MacOS/trade-bot"
codesign --force --deep --sign - "$app"
ditto -c -k --keepParent "$app" "$out"
echo "built $out"
