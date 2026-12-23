#!/bin/bash
# 收集链接进程序的 Rust 依赖的许可证：scripts/licenses.sh <目标三元组> <输出文件>
# 前面是清单，后面是各 crate 包里带的许可证原文（相同的只印一次）。需要 jq。
set -euo pipefail
cd "$(dirname "$0")/.."
target=$1 out=$2
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# 只算会链接进去的（不含 dev、build 依赖和编译期才用的过程宏），且按目标平台裁剪
cargo tree --locked --target "$target" -e normal,no-proc-macro --prefix none --format '{p}' |
  awk '$1 != "cantabox-gui" { sub(/^v/, "", $2); print $1 " " $2 }' | sort -u >"$tmp/used"
cargo metadata --locked --format-version 1 --filter-platform "$target" |
  jq -r '.packages[] | [.name + " " + .version, .license // "见包内文件", .repository // "", .manifest_path, (.authors | join(", "))] | join("\t")' |
  tr -d '\r' | tr '\\' '/' >"$tmp/all"
awk -F'\t' 'NR == FNR { used[$0] = 1; next } $1 in used' "$tmp/used" "$tmp/all" | sort >"$tmp/deps"
[ "$(wc -l <"$tmp/deps")" -eq "$(wc -l <"$tmp/used")" ] || { echo "依赖清单对不上" >&2; exit 1; }

hash() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -c1-64; }
{
  echo "CantaBox GUI 链接了以下 Rust 依赖 / Rust crates linked into CantaBox GUI"
  echo
  awk -F'\t' '{ print $1 "  (" $2 ")  " $3 }' "$tmp/deps"
} >"$out"

mkdir "$tmp/texts"
while IFS=$'\t' read -r name license _ manifest authors; do
  found=
  for file in "${manifest%/*}"/{LICENSE,LICENCE,COPYING,NOTICE,UNLICENSE,license}*; do
    [ -f "$file" ] || continue
    key=$(tr -d '\r' <"$file" | hash)
    tr -d '\r' <"$file" >"$tmp/texts/$key.txt"
    echo "$name" >>"$tmp/texts/$key.crates"
    found=1
  done
  [ -n "$found" ] || echo "$name  ($license)  $authors" >>"$tmp/bare"
done <"$tmp/deps"

for text in "$tmp/texts"/*.txt; do
  {
    echo
    echo "================================================================================"
    sort -u "${text%.txt}.crates" | paste -s -d ',' -
    echo "--------------------------------------------------------------------------------"
    cat "$text"
  } >>"$out"
done

if [ -s "$tmp/bare" ]; then
  {
    echo
    echo "================================================================================"
    echo "以下依赖发布的包里不带许可证文件，按括号里的许可证授权（原文见上面同名许可证）"
    echo "These crates ship no license file; they are licensed as stated (texts above):"
    echo
    cat "$tmp/bare"
  } >>"$out"
fi
