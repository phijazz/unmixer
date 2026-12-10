#!/bin/sh
# Build target/UnMixer.app (the bundle carries the microphone and audio-capture
# permissions) and target/UnMixer.driver (the virtual audio driver).
set -e
cd "$(dirname "$0")"
cargo build --release --workspace

APP=target/UnMixer.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp Info.plist "$APP/Contents/Info.plist"
cp assets/UnMixer.icns "$APP/Contents/Resources/UnMixer.icns"
cp uninstall.sh "$APP/Contents/Resources/uninstall.sh"
cp target/release/unmixer "$APP/Contents/MacOS/unmixer"
codesign --force --sign - "$APP"
echo "OK : $APP"

DRIVER=target/UnMixer.driver
rm -rf "$DRIVER"
mkdir -p "$DRIVER/Contents/MacOS"
cp driver/Info.plist "$DRIVER/Contents/Info.plist"
cp target/release/libunmixer_driver.dylib "$DRIVER/Contents/MacOS/UnMixerDriver"
codesign --force --sign - "$DRIVER"
echo "OK : $DRIVER"
