#!/bin/sh
# 用法: measure.sh <pid>  → 打印一个数字（MB）。口径见设计文档 §2：macOS footprint，Linux PSS。
set -e
pid=$1
case "$(uname)" in
Darwin)
  footprint -p "$pid" | awk '/Footprint:/ {
    v=$(NF-4); u=$(NF-3)
    # 形如 "Footprint: 1888 KB (16384 bytes per page)"
    for (i=1;i<=NF;i++) if ($i=="Footprint:") { v=$(i+1); u=$(i+2) }
    if (u=="KB") v/=1024; else if (u=="GB") v*=1024
    printf "%.0f\n", v; exit }'
  ;;
Linux)
  awk '/^Pss:/ { printf "%.0f\n", $2/1024; exit }' "/proc/$pid/smaps_rollup"
  ;;
*) echo "unsupported: $(uname)" >&2; exit 1 ;;
esac
