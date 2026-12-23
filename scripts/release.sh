#!/bin/sh
# Builds Toss for Apple silicon and Intel, and packs it as a disk image in dist/.
# Needs both Rust targets once: rustup target add aarch64-apple-darwin x86_64-apple-darwin
set -e
cd "$(dirname "$0")/.."
version=$(sed -n 's/.*"version": "\(.*\)".*/\1/p' app/tauri.conf.json)
export MACOSX_DEPLOYMENT_TARGET=12.0
(cd app && npx --yes @tauri-apps/cli@2 build --target universal-apple-darwin --bundles app)
app=target/universal-apple-darwin/release/bundle/macos/Toss.app
codesign --verify --deep --strict "$app"
folder=$(mktemp -d)
cp -R "$app" "$folder/"
ln -s /Applications "$folder/Applications"
mkdir -p dist
hdiutil create -quiet -ov -volname Toss -srcfolder "$folder" -fs APFS -format ULFO "dist/Toss-$version.dmg"
rm -rf "$folder"
shasum -a 256 "dist/Toss-$version.dmg"
