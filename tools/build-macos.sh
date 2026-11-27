#!/bin/bash
# Builds target/release/Swarm.app for macOS (13 and later), on a Mac, for
# the Mac's own architecture. Needs the Xcode command line tools
# (xcode-select --install), and on an Intel Mac nasm (brew install nasm).
#
# The app is the one swarm executable, in a bundle with an Info.plist: a
# Mac asks the person before an app uses the microphone, the camera or the
# screen, and won't let it at all without the reason to give them, which
# the Info.plist holds.
#
# Signing:
# - By default it's signed ad hoc (with no certificate): macOS runs it on
#   this Mac and remembers what it's been allowed, but on another Mac
#   Gatekeeper turns it away.
# - SWARM_SIGN_IDENTITY="Developer ID Application: …" signs it with that
#   certificate, with the hardened runtime and the microphone and camera
#   entitlements (security find-identity -v -p codesigning lists them).
# - SWARM_NOTARY_PROFILE=<profile> also has Apple notarise it and staples
#   the ticket, so any Mac opens it without a warning. The profile is made
#   once with: xcrun notarytool store-credentials <profile> --apple-id …
#   --team-id … (it asks for an app-specific password).
# Either way it ends with target/release/Swarm-macos-<arch>.zip, the app
# as it's published.
#
# The Opus library is built here first — once, into target/macos-deps —
# with its plain Makefile (the crate's own build of it needs autotools),
# and the crate is pointed at it rather than at Homebrew's, which is
# built for the macOS it was installed on. Built that way it's Opus's
# portable C, without its NEON code: still a small part of a call's work.
# Cargo builds in CARGO_TARGET_DIR if it's set, target/ otherwise.
set -euo pipefail
cd "$(dirname "$0")/.."
. tools/remap.sh
DEPS=$PWD/target/macos-deps
OUT=${CARGO_TARGET_DIR:-target}
APP=target/release/Swarm.app
# The oldest macOS the build runs on: 13, for screen sharing's
# ScreenCaptureKit (linked, so an older system wouldn't load the app at
# all). The C libraries built along the way (Opus, OpenH264) are built for
# it too.
export MACOSX_DEPLOYMENT_TARGET=13.0

TARGET=$(rustc -vV | sed -n 's/^host: //p')
# On an Intel Mac, without nasm, openh264 quietly builds without its
# assembly, and video encoding is slower. (On Apple silicon its assembly
# is built by the C compiler.)
if [[ $TARGET == x86_64-* ]] && ! command -v nasm > /dev/null; then
  echo "nasm is needed (brew install nasm), or video will be slow" >&2
  exit 1
fi

if [ ! -f "$DEPS/lib/libopus.a" ]; then
  SRC=$(ls -d ~/.cargo/registry/src/*/audiopus_sys-*/opus | head -1)
  rm -rf "$DEPS/opus-build" && mkdir -p "$DEPS/lib" && cp -r "$SRC" "$DEPS/opus-build"
  CFLAGS="-DHAVE_LRINTF" make -C "$DEPS/opus-build" -f Makefile.unix -j"$(sysctl -n hw.ncpu)" libopus.a > /dev/null 2>&1
  cp "$DEPS/opus-build/libopus.a" "$DEPS/lib/"
  echo "built Opus for macOS $MACOSX_DEPLOYMENT_TARGET into $DEPS"
fi

# OPUS_NO_PKG_CONFIG keeps the crate from finding Homebrew's.
OPUS_NO_PKG_CONFIG=1 OPUS_LIB_DIR="$DEPS/lib" OPUS_STATIC=1 cargo build --release "$(remap_paths "$TARGET")" "$@"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' cli/Cargo.toml | head -1)

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$OUT/release/swarm" "$APP/Contents/MacOS/swarm"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>org.swarm.Swarm</string>
  <key>CFBundleName</key><string>Swarm</string>
  <key>CFBundleDisplayName</key><string>Swarm</string>
  <key>CFBundleExecutable</key><string>swarm</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Swarm uses the microphone for voice and video calls.</string>
  <key>NSCameraUsageDescription</key><string>Swarm uses the camera for video calls and your picture.</string>
  <key>NSScreenCaptureUsageDescription</key><string>Swarm shares your screen when you choose to share it in a call.</string>
</dict>
</plist>
EOF
ZIP=target/release/Swarm-macos-${TARGET%%-*}.zip
if [ -z "${SWARM_SIGN_IDENTITY:-}" ]; then
  codesign --force --sign - "$APP"
else
  ENT="$DEPS/Swarm.entitlements"
  cat > "$ENT" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.security.device.audio-input</key><true/>
  <key>com.apple.security.device.camera</key><true/>
</dict>
</plist>
EOF
  codesign --force --options runtime --timestamp --entitlements "$ENT" --sign "$SWARM_SIGN_IDENTITY" "$APP"
fi
codesign --verify --strict "$APP"

rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
if [ -n "${SWARM_NOTARY_PROFILE:-}" ]; then
  xcrun notarytool submit "$ZIP" --keychain-profile "$SWARM_NOTARY_PROFILE" --wait
  xcrun stapler staple "$APP"
  # Zipped again, so the published copy carries the stapled ticket.
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
fi
echo "$APP"
echo "$ZIP"
