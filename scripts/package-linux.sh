#!/bin/bash
# 打 Linux 安装包：scripts/package-linux.sh [x64|arm64]（缺省本机架构），产物是 dist/ 里的 deb 与 AppImage。
# 只能在 Linux 上跑；要 jq、dpkg-deb
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-$(uname -m)}" in
  x64 | x86_64) arch=x64 target=x86_64-unknown-linux-gnu deb_arch=amd64 ai_arch=x86_64 ;;
  arm64 | aarch64) arch=arm64 target=aarch64-unknown-linux-gnu deb_arch=arm64 ai_arch=aarch64 ;;
  *) echo "用法: $0 [x64|arm64]" >&2; exit 2 ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
root=$tmp/root
lib=$root/usr/lib/cantabox-gui
doc=$root/usr/share/doc/cantabox-gui
icons=$root/usr/share/icons/hicolor/256x256/apps
mkdir -p "$lib" "$doc" "$icons" "$root/usr/bin" "$root/usr/share/applications" dist

scripts/fetch.sh kernels "linux-$arch" "$lib"
scripts/fetch.sh geo "$lib/geo"
cargo build --locked --release --target "$target"
cp "target/$target/release/cantabox-gui" "$lib/"
ln -s ../lib/cantabox-gui/cantabox-gui "$root/usr/bin/cantabox-gui"
cp packaging/linux/cantabox-gui.desktop "$root/usr/share/applications/"
cp assets/app-icon-256.png "$icons/cantabox-gui.png"
cp LICENSE packaging/THIRD-PARTY.md "$doc/"
scripts/licenses.sh "$target" "$doc/THIRD-PARTY-RUST.txt"
# mktemp 的目录是 0700，原样打进包里会让人读不了
chmod -R u+rwX,go+rX,go-w "$root"

# AppImage 与 deb 用同一棵树
appdir=$tmp/AppDir
cp -a "$root" "$appdir"
ln -s usr/lib/cantabox-gui/cantabox-gui "$appdir/AppRun"
cp packaging/linux/cantabox-gui.desktop "$appdir/"
cp assets/app-icon-256.png "$appdir/cantabox-gui.png"
tool=$(scripts/fetch.sh file appimagetool "linux-$arch")
runtime=$(scripts/fetch.sh file appimage-runtime "linux-$arch")
chmod +x "$tool"
ARCH=$ai_arch "$tool" --appimage-extract-and-run --no-appstream --runtime-file "$runtime" \
  "$appdir" "dist/CantaBox-$version-linux-$arch.AppImage"

mkdir "$root/DEBIAN"
sed -e "s/@VERSION@/$version/" -e "s/@ARCH@/$deb_arch/" packaging/linux/control >"$root/DEBIAN/control"
cp packaging/linux/prerm "$root/DEBIAN/prerm"
chmod 755 "$root/DEBIAN" "$root/DEBIAN/prerm"
dpkg-deb --root-owner-group --build "$root" "dist/CantaBox-$version-linux-$arch.deb"
