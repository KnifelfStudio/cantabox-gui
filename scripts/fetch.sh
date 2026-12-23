#!/bin/bash
# 打包和 CI 要下载的东西，一律校验摘要，缓存在 target/packaging-cache。三个平台的 bash 都能跑（Windows 用 Git Bash）。
#   scripts/fetch.sh kernels <系统-架构> <目录>   两个内核（linux、windows 连同 sing-box 的 libcronet）
#   scripts/fetch.sh geo <目录>                  地理数据，按 mihomo 要的文件名
#   scripts/fetch.sh file <名字> <系统-架构>      下载 kernels.lock 里的一项，打印缓存路径
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cache=$root/target/packaging-cache
mkdir -p "$cache"

sha256() { if command -v sha256sum >/dev/null; then sha256sum -c - >/dev/null; else shasum -a 256 -c - >/dev/null; fi; }
verify() { echo "$1  $2" | sha256; } # 摘要 文件
download() { # 地址 文件：-R 让文件带上游的修改时间（地理数据靠它分新旧）
  curl -fsSL -R --retry 3 -o "$2.part" "$1"
  mv "$2.part" "$2"
}

locked() { # 名字 系统-架构 → 缓存里校验过的文件路径
  local sha url file
  read -r sha url < <(tr -d '\r' <"$root/packaging/kernels.lock" | awk -v n="$1" -v p="$2" '$1 == n && $2 == p { print $3, $4 }') ||
    { echo "kernels.lock 里没有 $1 $2" >&2; return 1; }
  file=$cache/${url##*/}
  verify "$sha" "$file" 2>/dev/null || download "$url" "$file"
  verify "$sha" "$file" || { echo "$1 摘要对不上: $file" >&2; return 1; }
  echo "$file"
}

# Windows runner 的 Git Bash 里没有 unzip，用系统自带的 tar.exe（它认 zip；应用里更新内核也用它）
unzip_to() { # zip 目录
  if command -v unzip >/dev/null; then
    unzip -q "$1" -d "$2"
  else
    "$SYSTEMROOT/System32/tar.exe" -xf "$(cygpath -w "$1")" -C "$(cygpath -w "$2")"
  fi
}

kernels() { # 系统-架构 目录
  local name file tmp exe=""
  case $1 in windows-*) exe=.exe ;; esac
  mkdir -p "$2"
  for name in mihomo sing-box; do
    file=$(locked "$name" "$1")
    tmp=$(mktemp -d)
    case $file in
      *.tar.gz) tar -xzf "$file" -C "$tmp" --strip-components 1 ;;
      *.zip) unzip_to "$file" "$tmp" ;;
      *.gz) gunzip -c "$file" >"$tmp/$name" ;;
    esac
    # 压缩包里有的套一层目录，mihomo 的 zip 里名字还带平台
    find "$tmp" -type f \( -name "$name$exe" -o -name "$name-*$exe" \) ! -name '*.zip' -exec cp {} "$2/$name$exe" \;
    case $1 in linux-* | windows-*) find "$tmp" -type f -name 'libcronet*' -exec cp {} "$2/" \; ;; esac
    rm -rf "$tmp"
    [ -f "$2/$name$exe" ] || { echo "$file 里没有找到 $name" >&2; return 1; }
    chmod 755 "$2/$name$exe"
  done
  # naive 靠它，缺了要在打包时就知道
  case $1 in
    linux-*) [ -f "$2/libcronet.so" ] || { echo "sing-box 包里没有 libcronet.so" >&2; return 1; } ;;
    windows-*) [ -f "$2/libcronet.dll" ] || { echo "sing-box 包里没有 libcronet.dll" >&2; return 1; } ;;
  esac
}

# 地理数据：上游只有每天覆盖的 latest，写不死版本，按它附带的摘要校验（6a 设计 §2）
geo() { # 目录
  local base=https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest pair src
  mkdir -p "$1"
  for pair in geoip.metadb:geoip.metadb geosite.dat:GeoSite.dat geoip.dat:GeoIP.dat GeoLite2-ASN.mmdb:ASN.mmdb; do
    src=${pair%:*}
    download "$base/$src" "$cache/$src"
    download "$base/$src.sha256sum" "$cache/$src.sha256sum"
    (cd "$cache" && sha256 <"$src.sha256sum") || { echo "$src 摘要对不上（上游可能正在更新，重跑一次）" >&2; return 1; }
    # -p 保住修改时间
    cp -p "$cache/$src" "$1/${pair#*:}"
  done
}

case "${1:-}" in
  kernels) kernels "$2" "$3" ;;
  geo) geo "$2" ;;
  file) locked "$2" "$3" ;;
  *) echo "用法: $0 kernels <系统-架构> <目录> | geo <目录> | file <名字> <系统-架构>" >&2; exit 2 ;;
esac
