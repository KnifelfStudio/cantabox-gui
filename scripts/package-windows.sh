#!/bin/bash
# 打 Windows 安装程序：scripts/package-windows.sh [x64|arm64]（缺省 x64），产物在 dist/。
# 在 Windows 的 Git Bash 里跑；要 jq、unzip、NSIS
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-x64}" in
  x64) arch=x64 target=x86_64-pc-windows-msvc ;;
  arm64) arch=arm64 target=aarch64-pc-windows-msvc ;;
  *) echo "用法: $0 [x64|arm64]" >&2; exit 2 ;;
esac

makensis=$(command -v makensis || echo "/c/Program Files (x86)/NSIS/makensis.exe")
[ -x "$makensis" ] || { echo "找不到 NSIS（makensis）" >&2; exit 1; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
stage=target/windows-$arch
rm -rf "$stage"
mkdir -p "$stage" dist

scripts/fetch.sh kernels "windows-$arch" "$stage"
scripts/fetch.sh geo "$stage/geo"
cargo build --locked --release --target "$target"
cp "target/$target/release/cantabox-gui.exe" assets/app-icon.ico LICENSE packaging/THIRD-PARTY.md "$stage/"
scripts/licenses.sh "$target" "$stage/THIRD-PARTY-RUST.txt"

# NSIS 要 Windows 写法的路径
win() { cygpath -w "$PWD/$1"; }
"$makensis" -V2 -INPUTCHARSET UTF8 "-DVERSION=$version" "-DSRC=$(win "$stage")" \
  "-DOUT=$(win "dist/CantaBox-$version-windows-$arch-setup.exe")" "-DICON=$(win assets/app-icon.ico)" \
  "$(win packaging/windows/installer.nsi)"
