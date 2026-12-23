#!/bin/sh
# 在 macOS（或任何一台开发机）上对 Linux 与 Windows 目标做类型检查，不链接、不运行。
# 3b 起这两个平台没有真机可测，至少要保证它们能编译（含测试代码）。
#
# 绕开的东西，只为让 `cargo check` 跑得下去：
#   Linux   —— fontconfig 的 build.rs 要 pkg-config：给两个空的 .pc 文件
#   Windows —— aws-lc-sys 的 build.rs 要 Windows 头文件：C 编译器/归档器换成只建空文件的桩
# `cargo check` 不链接，所以桩产出的空文件无所谓。这条路径不能用来出可发布的二进制。
#
# 用法: scripts/check-cross.sh [linux|windows]   （缺省两个都查）
#       CROSS_CMD=clippy scripts/check-cross.sh   （把 `cargo check` 换成 `cargo clippy`）
set -eu
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir "$tmp/pc"
for n in fontconfig freetype2; do
  printf 'Name: %s\nDescription: stub for cargo check\nVersion: 2.15.0\nLibs: -l%s\nCflags:\n' "$n" "$n" >"$tmp/pc/$n.pc"
done

cat >"$tmp/fakecc" <<'EOF'
#!/bin/sh
prev=""
for a in "$@"; do
  case "$prev" in -o) : >"$a" 2>/dev/null ;; esac
  case "$a" in
    -out:* | /out:* | -OUT:* | /OUT:*) : >"${a#*:}" 2>/dev/null ;;
    -Fo* | /Fo*) : >"${a#???}" 2>/dev/null ;;
  esac
  prev="$a"
done
exit 0
EOF
chmod +x "$tmp/fakecc"

want=${1:-all}
if [ "$want" = all ] || [ "$want" = linux ]; then
  echo "== x86_64-unknown-linux-gnu"
  PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH="$tmp/pc" \
    CC_x86_64_unknown_linux_gnu="$tmp/fakecc" AR_x86_64_unknown_linux_gnu="$tmp/fakecc" \
    CXX_x86_64_unknown_linux_gnu="$tmp/fakecc" \
    cargo "${CROSS_CMD:-check}" --all-targets --target x86_64-unknown-linux-gnu
fi
if [ "$want" = all ] || [ "$want" = windows ]; then
  echo "== x86_64-pc-windows-msvc"
  CC_x86_64_pc_windows_msvc="$tmp/fakecc" AR_x86_64_pc_windows_msvc="$tmp/fakecc" \
    CXX_x86_64_pc_windows_msvc="$tmp/fakecc" \
    cargo "${CROSS_CMD:-check}" --all-targets --target x86_64-pc-windows-msvc
fi
