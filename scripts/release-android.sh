#!/bin/sh
# Builds Toss for Android phones into dist/Toss.apk.
# Needs a JDK (JAVA_HOME), the Android SDK (ANDROID_HOME), its NDK (NDK_HOME), and once:
# rustup target add aarch64-linux-android
# The signing key is described by ~/.config/toss/signing.properties. Android only updates an app that is signed
# with the same key, so that folder must never get lost, nor become public.
set -e
cd "$(dirname "$0")/.."
[ -f "$HOME/.config/toss/signing.properties" ] || { echo "The signing key is missing."; exit 1; }
(cd app && npx --yes @tauri-apps/cli@2 android build --apk --target aarch64 --ci)
mkdir -p dist
cp app/gen/android/app/build/outputs/apk/universal/release/app-universal-release.apk dist/Toss.apk
shasum -a 256 dist/Toss.apk
