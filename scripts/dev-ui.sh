#!/bin/sh
# 在隔离的 HOME 里起托盘和窗口看界面：假订阅，混合端口 17890，不碰真实数据目录。关窗即结束。
# CANTABOX_DEV=1：系统代理开关只打一行日志，TUN 服务当作没装，不碰正在用的那个 CantaBox。
# BIN=target/debug/cantabox-gui 用现成的程序，不等 release 构建；DEV_HOME 换数据目录。
# 路径放 /tmp 下是因为 macOS 的套接字路径上限 104 字节。
set -e
root=$(cd "$(dirname "$0")/.." && pwd)
H=${DEV_HOME:-/tmp/cbx-dev}
D="$H/Library/Application Support/cantabox-gui"
mkdir -p "$D/subs"
if [ -n "$DEV_EMPTY" ]; then settings='{"mixed_port":17890}'; else settings='{"mixed_port":17890,"active":"demo"}'; fi
[ -f "$D/settings.json" ] || echo "$settings" > "$D/settings.json"
# 窗口由本脚本起，让托盘别再开一个（设置里没有这个键就补上静默启动）
grep -q '"silent_start"' "$D/settings.json" || sed -i.bak '1s/^{/{"silent_start":true,/' "$D/settings.json"
if [ -z "$DEV_EMPTY" ] && [ ! -f "$D/subs/demo.json" ]; then
  cat > "$D/demo-source.yaml" <<'YAML'
proxies:
  - {name: 香港 01, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 香港 IEPL 专线 03 · 流媒体解锁 · 倍率 1.5x, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 日本 01, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 本机直出, type: direct}
proxy-providers:
  示例节点集: {type: inline, payload: [{name: 集内 直出, type: direct}, {name: 集内 新加坡 01, type: socks5, server: 127.0.0.1, port: 9}]}
  连不上的节点集: {type: http, url: "http://127.0.0.1:9/nodes.yaml", interval: 86400}
rule-providers:
  示例规则集: {type: inline, behavior: domain, payload: [+.ads.example.com, +.track.example.com]}
  连不上的规则集: {type: http, behavior: domain, url: "http://127.0.0.1:9/rules.yaml", interval: 86400}
proxy-groups:
  - {name: PROXY, type: select, proxies: [自动选择, DIRECT, 本机直出, 香港 01, 香港 IEPL 专线 03 · 流媒体解锁 · 倍率 1.5x, 日本 01], use: [示例节点集, 连不上的节点集]}
  - {name: 流媒体, type: select, proxies: [PROXY, 日本 01]}
  - {name: 自动选择, type: url-test, proxies: [本机直出, 日本 01], url: "http://127.0.0.1:9/", interval: 3600}
rules:
  - RULE-SET,示例规则集,REJECT
  - RULE-SET,连不上的规则集,DIRECT
  - MATCH,PROXY
YAML
  cp "$D/demo-source.yaml" "$D/subs/demo.yaml"
  printf '{"id":"demo","name":"示例订阅","url":"%s","kind":"mihomo","used":41019000000,"total":214748364800,"expire":1803859200,"updated_at":%s}\n' \
    "$D/demo-source.yaml" "$(date +%s)" > "$D/subs/demo.json"
fi
# 要在改 HOME 之前编译，否则找不到 cargo 的缓存
[ -n "$BIN" ] || cargo build --release --manifest-path "$root/Cargo.toml"
BIN=${BIN:-$root/target/release/cantabox-gui}
export CANTABOX_MIHOMO="${CANTABOX_MIHOMO:-$root/spikes/relay/bin/mihomo}"
export CANTABOX_SINGBOX="${CANTABOX_SINGBOX:-$root/spikes/relay/bin/sing-box}"
export CANTABOX_DEV=1
export HOME="$H"
"$BIN" &
tray=$!
# 托盘收到 SIGTERM 会自己停内核；它也可能已经先死了（验收“连不上托盘”时），所以内核再收一遍，kill 失败也不能让 set -e 跳过。
# 只匹配内核进程：单按目录匹配会误杀命令行里带这个路径的其他进程
trap 'kill $tray 2>/dev/null || true; pkill -f "/(mihomo|sing-box) .*$H/" 2>/dev/null || true' EXIT INT TERM
sleep 2
"$BIN" ui
