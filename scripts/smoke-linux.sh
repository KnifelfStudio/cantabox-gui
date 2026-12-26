#!/bin/bash
# 在全新的机器上（CI）装一遍 dist/ 里的包：会装卸系统软件包、建 systemd 单元，别在自己的机器上跑。
# 要免密 sudo、xvfb、dbus、jq、cargo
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

# 把 dist/ 里的 deb 改个版本号重新打：包里的程序不变。第三个参数非空时程序换成一打开就退出的
repack() { # 新文件 版本 [坏的]
  rm -rf "$tmp/re"
  dpkg-deb -R "$deb" "$tmp/re"
  sed -i "s/^Version: .*/Version: $2/" "$tmp/re/DEBIAN/control"
  if [ -n "${3-}" ]; then printf '#!/bin/sh\nexit 1\n' >"$tmp/re$lib/cantabox-gui"; fi
  dpkg-deb --root-owner-group --build "$tmp/re" "$1" >/dev/null
}

# 换上一个包，等收尾进程把应用打开。窗口进程的命令行留在 $tmp/running
upgrade() { # 种类 安装包 版本 装着的那个文件（只有 AppImage 用） HOME
  mkdir -p "$5"
  env -u XDG_DATA_HOME -u XDG_CONFIG_HOME HOME="$5" PATH="$tmp/stubs:$PATH" \
    SMOKE_KIND="$1" SMOKE_FILE="$2" SMOKE_VERSION="$3" SMOKE_TARGET="$4" \
    xvfb-run -a dbus-run-session -- bash -c '
    "$1" --ignored --exact update::upgrade::tests::smoke_upgrade --nocapture || exit 1
    for _ in $(seq 60); do
      pgrep -f "cantabox-gui[ ]ui" >/dev/null && break
      sleep 1
    done
    # 新版起来 10 秒后清掉旧的
    sleep 15
    ok=0
    pgrep -af "cantabox-gui[ ]ui" || { echo "升级之后应用没起来"; ok=1; }
    pgrep -af "cantabox-gui[ ]ui" >"$2" || true
    # AppImage 里托盘进程的名字是 AppRun
    pkill -x "cantabox-gui|AppRun" || true
    sleep 3
    exit $ok
  ' _ "$driver" "$tmp/running"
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

echo "== 应用内升级（deb，装着 TUN 服务）"
version=$(dpkg-deb -f "$deb" Version)
installed() { dpkg-query -W -f '${Version}' cantabox-gui; }
driver=$(cargo test --locked --no-run --bin cantabox-gui --message-format=json |
  jq -r 'select(.executable != null and .profile.test) | .executable')
# CI 上没有人点授权框
mkdir "$tmp/stubs"
printf '#!/bin/sh\nexec sudo "$@"\n' >"$tmp/stubs/pkexec"
chmod +x "$tmp/stubs/pkexec"
repack "$tmp/old.deb" 0.0.1
sudo apt-get install -y --allow-downgrades "$tmp/old.deb"
[ "$(installed)" = 0.0.1 ]
upgrade deb "$deb" "$version" / "$tmp/up-deb"
[ "$(installed)" = "$version" ]
grep -F " $lib/cantabox-gui ui" "$tmp/running"
[ ! -e "$tmp/up-deb/.local/share/cantabox-gui/upgrade" ]
systemctl is-active cantabox-gui.service

echo "== 新版起不来：打开旧版的副本"
repack "$tmp/broken.deb" "$version.1" broken
upgrade deb "$tmp/broken.deb" "$version.1" / "$tmp/up-deb"
[ "$(installed)" = "$version.1" ]
grep -F "/upgrade/old/cantabox-gui ui" "$tmp/running"
sudo apt-get install -y --allow-downgrades "./$deb"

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

echo "== 应用内升级（AppImage）"
mkdir "$tmp/my apps"
mine="$tmp/my apps/CantaBox.AppImage"
# 末尾多一个字节不影响运行，但和新的分得清
{ cat "$appimage"; echo; } >"$mine"
chmod +x "$mine"
upgrade appimage "$appimage" "$version" "$mine" "$tmp/up-image"
cmp "$mine" "$appimage"
[ -x "$mine" ]
[ -z "$(ls -A "$tmp/my apps" | grep -v '^CantaBox.AppImage$')" ]
echo "== 新版起不来：换回旧的"
printf '#!/bin/sh\nexit 1\n' >"$tmp/broken.AppImage"
upgrade appimage "$tmp/broken.AppImage" 99.0.0 "$mine" "$tmp/up-image"
cmp "$mine" "$appimage"
echo "冒烟通过"
