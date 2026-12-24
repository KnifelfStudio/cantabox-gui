#!/bin/bash
# 打 macOS 安装包：scripts/package-macos.sh [arm64|x64]（缺省本机架构），产物在 dist/。
# 只用系统自带工具；ad-hoc 签名，不公证（6a 设计 §1）
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-$(uname -m)}" in
  arm64) arch=arm64 target=aarch64-apple-darwin ;;
  x64 | x86_64) arch=x64 target=x86_64-apple-darwin ;;
  *) echo "用法: $0 [arm64|x64]" >&2; exit 2 ;;
esac

app=dist/CantaBox.app
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir -p dist
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
scripts/fetch.sh kernels "macos-$arch" "$app/Contents/MacOS"
scripts/fetch.sh geo "$app/Contents/Resources/geo"

MACOSX_DEPLOYMENT_TARGET=12.0 cargo build --locked --release --target "$target"
cp "target/$target/release/cantabox-gui" "$app/Contents/MacOS/"
sed "s/@VERSION@/$version/" packaging/Info.plist >"$app/Contents/Info.plist"
cp LICENSE packaging/THIRD-PARTY.md "$app/Contents/Resources/"
scripts/licenses.sh "$target" "$app/Contents/Resources/THIRD-PARTY-RUST.txt"

iconset=$tmp/icon.iconset
mkdir "$iconset"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/app-icon.png --out "$iconset/icon_${s}x$s.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) assets/app-icon.png --out "$iconset/icon_${s}x$s@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/icon.icns"

# 先签里面的内核，再签整包
codesign --force --sign - "$app/Contents/MacOS/mihomo" "$app/Contents/MacOS/sing-box"
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"

dmg=dist/CantaBox-$version-macos-$arch.dmg
mkdir "$tmp/dmg"
cp -Rp "$app" "$tmp/dmg/"
ln -s /Applications "$tmp/dmg/Applications"
# 托管 runner 上系统扫描进程偶尔占着 hdiutil 的临时卷，create 报 Resource busy（actions/runner-images#7522）
for try in 1 2 3 4 5; do
  hdiutil create -volname CantaBox -srcfolder "$tmp/dmg" -ov -format UDZO "$dmg" >/dev/null && break
  [ "$try" -lt 5 ] || exit 1
  sleep $((try * 5))
done
echo "$dmg"
