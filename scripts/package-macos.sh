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

cache=target/packaging-cache
app=dist/CantaBox.app
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

verify() { echo "$1  $2" | shasum -a 256 -c - >/dev/null; } # 摘要 文件
download() { # 地址 文件：-R 让文件带上游的修改时间（地理数据靠它分新旧）
  curl -fsSL -R --retry 3 -o "$2.part" "$1"
  mv "$2.part" "$2"
}

mkdir -p "$cache" dist
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/geo"

# 内核：版本与摘要写死在 packaging/kernels.lock
for name in mihomo sing-box; do
  read -r sha url < <(awk -v n="$name" -v a="$arch" '$1 == n && $2 == a { print $3, $4 }' packaging/kernels.lock)
  file=$cache/${url##*/}
  verify "$sha" "$file" 2>/dev/null || download "$url" "$file"
  verify "$sha" "$file" || { echo "$name 摘要对不上: $file" >&2; exit 1; }
  case $file in
    *.tar.gz) tar -xzf "$file" -C "$tmp" --strip-components 1 && mv "$tmp/$name" "$app/Contents/MacOS/$name" ;;
    *.gz) gunzip -c "$file" >"$app/Contents/MacOS/$name" ;;
  esac
  chmod 755 "$app/Contents/MacOS/$name"
done

# 地理数据：上游只有每天覆盖的 latest，写不死版本，按它附带的摘要校验（6a 设计 §2）
geo=https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest
for pair in geoip.metadb:geoip.metadb geosite.dat:GeoSite.dat geoip.dat:GeoIP.dat GeoLite2-ASN.mmdb:ASN.mmdb; do
  src=${pair%:*} dst=${pair#*:}
  download "$geo/$src" "$cache/$src"
  download "$geo/$src.sha256sum" "$cache/$src.sha256sum"
  (cd "$cache" && shasum -a 256 -c "$src.sha256sum" >/dev/null) || { echo "$src 摘要对不上（上游可能正在更新，重跑一次）" >&2; exit 1; }
  # -p 保住修改时间
  cp -p "$cache/$src" "$app/Contents/Resources/geo/$dst"
done

MACOSX_DEPLOYMENT_TARGET=12.0 cargo build --release --target "$target"
cp "target/$target/release/cantabox-gui" "$app/Contents/MacOS/"
sed "s/@VERSION@/$version/" packaging/Info.plist >"$app/Contents/Info.plist"
cp LICENSE packaging/THIRD-PARTY.md "$app/Contents/Resources/"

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
hdiutil create -volname CantaBox -srcfolder "$tmp/dmg" -ov -format UDZO "$dmg" >/dev/null
echo "$dmg"
