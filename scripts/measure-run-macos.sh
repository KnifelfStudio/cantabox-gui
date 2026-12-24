#!/bin/sh
# 用法: measure-run-macos.sh [winit-femtovg|winit-software]（缺省用程序自带的选择）  → 依次量 托盘 / 开窗30秒 / 关窗30秒（需给终端辅助功能权限）
# 用的是当前 HOME 里的数据：机器上装着 CantaBox 时先把 HOME 指到临时目录（路径要短，套接字上限 103 字节）
set -e
# 不碰系统代理和 TUN 服务
export CANTABOX_DEV=1
BIN=${BIN:-./target/release/cantabox-gui}
[ -n "$1" ] && export SLINT_BACKEND=$1
M=$(dirname "$0")/measure.sh
$BIN & TRAY=$!
sleep 5
# 静默启动关着时托盘会自己开窗：先关掉，量的才是“仅托盘”
pkill -P $TRAY -f ' ui$' && sleep 5 || true
echo "tray_only      $($M $TRAY)"
# 按 pid 找：装好的 CantaBox 与它同名
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $TRAY) to click menu item \"打开窗口\" of menu 1 of menu bar item 1 of menu bar 1" >/dev/null
sleep 30
WIN=$(pgrep -P $TRAY -f ' ui$' | head -1)
echo "window_open    $($M $WIN)   (tray: $($M $TRAY))"
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $WIN) to click button 1 of window 1" >/dev/null
sleep 30
echo "after_close    $($M $TRAY)"
kill $TRAY
