#!/bin/sh
# Собирает target/LanDrop.app для процессора этого Mac.
# С --universal — для Apple Silicon и Intel сразу, из двух готовых половин: cargo build --release --locked --target aarch64-apple-darwin --target x86_64-apple-darwin
# Нужен Rust: https://rustup.rs
set -eu
cd "$(dirname "$0")/.."
if [ "${1:-}" = --universal ]; then
  mkdir -p target/release
  lipo -create target/aarch64-apple-darwin/release/landrop target/x86_64-apple-darwin/release/landrop -output target/release/landrop
else
  cargo build --release --locked
fi

app=target/LanDrop.app/Contents
icons=target/icon.iconset
rm -rf target/LanDrop.app
mkdir -p "$app/MacOS" "$app/Resources" "$icons"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/icon.png --out "$icons/icon_${s}x$s.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) assets/icon.png --out "$icons/icon_${s}x$s@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$app/Resources/icon.icns"
cp mac/Info.plist "$app/Info.plist"
cp target/release/landrop "$app/MacOS/LanDrop"
codesign --force -s - target/LanDrop.app
echo "Готово: target/LanDrop.app"
