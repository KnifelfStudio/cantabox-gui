#!/bin/bash
# 在全新的机器上（CI）装一遍 dist/ 里的包：会装卸系统软件包、建 systemd 单元，别在自己的机器上跑。
# 要免密 sudo、xvfb、dbus
set -euo pipefail
cd "$(dirname "$0")/.."
deb=$(ls dist/*.deb) appimage=$(ls dist/*.AppImage)
lib=/usr/lib/cantabox-gui
tmp=$(mktemp -d)
# `! 命令` 不会触发 set -e，反向检查一律走这里
refuse() { if "$@"; then echo "不该成立: $*" >&2; exit 1; fi; }
missing_libs() { ldd "$1" | grep 'not found'; }

# 包内内核用包内地理数据自检：下载地址指向死端口，缺数据就会失败
check_kernels() { # 装好的程序目录
  local home=$tmp/kernel-home
  rm -rf "$home"
  mkdir -p "$home"
  cp "$1"/geo/* "$home/"
  cat >"$home/config.yaml" <<'EOF'
geox-url: { geoip: "http://127.0.0.1:1/a", geosite: "http://127.0.0.1:1/b", mmdb: "http://127.0.0.1:1/c", asn: "http://127.0.0.1:1/d" }
rules:
  - GEOSITE,cn,DIRECT
  - GEOIP,CN,DIRECT
  - IP-ASN,13335,DIRECT
  - MATCH,DIRECT
EOF
  "$1/mihomo" -t -d "$home" -f "$home/config.yaml"
  "$1/sing-box" version
  # naive 要用的库得能被装载起来
  refuse missing_libs "$1/libcronet.so"
}

# 起托盘（它顺带开窗），过一会两个进程都还活着
run_app() { # 程序
  env -u XDG_DATA_HOME -u XDG_CONFIG_HOME HOME="$tmp/home-$RANDOM" xvfb-run -a dbus-run-session -- bash -c '
    "$1" >"$2" 2>&1 & pid=$!
    sleep 10
    ok=0
    kill -0 $pid 2>/dev/null || { echo "托盘进程退出了"; ok=1; }
    # 写成 [ ]：pgrep -f 否则会匹配到本脚本自己的命令行
    pgrep -f "cantabox-gui[ ]ui" >/dev/null || { echo "窗口进程没起来"; ok=1; }
    [ -f "$HOME/.local/share/cantabox-gui/mihomo/geoip.metadb" ] || { echo "地理数据没有播种"; ok=1; }
    pkill -f "cantabox-gui[ ]ui" || true
    kill $pid 2>/dev/null || true
    wait $pid 2>/dev/null || true
    cat "$2"
    exit $ok
  ' _ "$1" "$tmp/app.log"
}

echo "== deb 安装"
sudo apt-get install -y "./$deb"
check_kernels "$lib"
refuse missing_libs "$lib/cantabox-gui"
run_app cantabox-gui

echo "== 升级不动 TUN 服务，卸载时移除"
printf '[Service]\nExecStart=/bin/sleep infinity\n[Install]\nWantedBy=multi-user.target\n' |
  sudo tee /etc/systemd/system/cantabox-gui.service >/dev/null
sudo mkdir -p /opt/cantabox/bin
sudo systemctl daemon-reload
sudo systemctl enable --now cantabox-gui.service
sudo apt-get install -y --reinstall "./$deb"
systemctl is-active cantabox-gui.service
[ -d /opt/cantabox ]
sudo apt-get remove -y cantabox-gui
refuse systemctl is-active cantabox-gui.service
[ ! -e /etc/systemd/system/cantabox-gui.service ]
[ ! -e /opt/cantabox ]
[ ! -e "$lib" ]

echo "== AppImage"
chmod +x "$appimage"
(cd "$tmp" && "$OLDPWD/$appimage" --appimage-extract >/dev/null)
check_kernels "$tmp/squashfs-root$lib"
run_app "$PWD/$appimage"
echo "冒烟通过"
