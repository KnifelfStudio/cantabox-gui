# 第六阶段 6a 设计：macOS 安装包

日期：2026-12-23　状态：已确认

主设计：`2026-12-21-cantabox-gui-design.md`（§10、§12）。标记：**[定]** 用户确认过的；**[提]** 我补的，可以改；**[验]** 实测过的。

## 0. 第六阶段的范围 [定]

公开发到 GitHub，暂不签名公证。拆成三块：

- **6a**（本文）：macOS 安装包。
- **6b**：GitHub 仓库与 Actions，出 Windows、Linux 包。推送前要处理：历史提交里的 `docs/superpowers/phase1/report.md` 写着服务器 IP（改写历史，或只推不带历史的代码，届时再定）。
- **6c**：应用内检查更新。应用升级后 TUN 服务里的 `cantabox-gui` 和内核仍是旧的（服务只比对协议号），一起在这里处理。

## 1. 产物 [定]

`scripts/package-macos.sh [arm64|x64]` 生成 `dist/CantaBox.app` 和 `dist/CantaBox-<版本>-macos-<架构>.dmg`。只用系统自带工具（`curl`、`shasum`、`sips`、`iconutil`、`codesign`、`hdiutil`），不加依赖。ad-hoc 签名，不公证：从网上下载的首次打开会被拦，要在“系统设置 → 隐私与安全性”里点“仍要打开”。

最低系统 macOS 12 **[提]**（内核用的 Go 版本要求）。

## 2. 包里放什么

```
CantaBox.app/Contents/
  Info.plist            CFBundleIdentifier = io.cantabox.gui（与开机启动项同名）
  MacOS/cantabox-gui, mihomo, sing-box
  Resources/icon.icns
  Resources/geo/geoip.metadb, GeoSite.dat, GeoIP.dat, ASN.mmdb
  Resources/LICENSE, THIRD-PARTY.md
```

- 内核放在可执行文件旁边：现有查找顺序直接认得。
- 内核版本与 sha256 写死在 `packaging/kernels.lock`。
- 地理数据**不能写死版本** **[验]**：`meta-rules-dat` 只有一个每天覆盖的 `latest` 发布，`release` 分支是每天强推的单个提交。打包时取最新版，按它附带的 `.sha256sum` 校验。
- 四个文件名是 mihomo 1.19.35 缺文件时自己要下载的名字 **[验]**：`GEOIP` → `geoip.metadb`（`geodata-mode: true` 时 `GeoIP.dat`），`GEOSITE` → `GeoSite.dat`，`IP-ASN` → `ASN.mmdb`。

## 3. 代码改动

### 3.1 内核版本取舍 [定]

数据目录和程序旁边都有内核时，用版本高的；一样高用数据目录的。一边报不出版本号就用另一边。环境变量仍然最优先。只在启动时查一次（引擎会缓存路径）。

### 3.2 地理数据 [定]

托盘启动时、起内核之前，把包里 `Resources/geo/` 的文件复制到 `<数据目录>/mihomo/`：目标缺失，或包里的修改时间更新才复制。打包时用上游的 `Last-Modified` 当修改时间。先写临时文件再改名（托盘崩溃后留下的内核可能正映射着旧文件）。复制失败只记日志，内核缺数据会自己下载。

**应用内不下载地理数据**：只随应用升级更新。与主设计 §10“更新跟随内核更新”不同。订阅开了 `geo-auto-update` 的也不更新：下载的文件是所有订阅共用的，一个订阅能改掉别的订阅的分流结果（2026-12-24 改，原先允许）。

### 3.3 再次双击应用 [定]

macOS 不会起第二个进程，只给在跑的那个发 reopen 事件。托盘进程接住它并开窗（`NSAppleEventManager`；winit 占着应用代理，不能换）。

### 3.4 从临时路径运行 [定]

没拖进“应用程序”就打开的下载件，系统从 `…/AppTranslocation/…` 运行它。这时拒绝打开“开机启动”，提示先移动。

### 3.5 图标 [定]

原创图标，源文件是 `assets/icon.svg`（一只打开盖子在唱歌的纸箱，2026-12-24 换），由 `packaging/icon.swift` 出图，生成物入库：`assets/app-icon.png`（1024）和 `assets/icon.png`（托盘用）。

## 4. 测试

- 单测：版本取舍、地理数据复制、临时路径判断。
- 本机实装：隔离 `HOME`、含 `GEOIP`/`GEOSITE`/`IP-ASN` 规则且 `geox-url` 指向死端口的订阅能起内核（证明用的是包里的数据）；再次打开应用能开窗；窗口正常显示、托盘不占 Dock。
- x64 包没有 Intel 真机，最多在 Rosetta 下试启动。
- 从安装包装 TUN 服务要用户输密码。

## 5. 不做

签名公证、应用内下载地理数据、通用二进制（两个架构分开打包）、Rust 依赖的许可证清单（6b 发布前补）。
