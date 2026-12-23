# 第六阶段 6a 报告（macOS 安装包）

日期：2026-12-24　开发机：macOS 27.3（M4）　**包没有装进 `/Applications` 试过，也没走过“从网上下载后首次打开”。**

设计见 `docs/superpowers/specs/2026-12-23-phase6a-macos-package-design.md`，计划见 `docs/superpowers/plans/2026-12-23-phase6a-macos-package.md`。

## 做了什么

- **打包脚本** `scripts/package-macos.sh [arm64|x64]`：出 `dist/CantaBox.app` 和 dmg。内核版本与摘要在 `packaging/kernels.lock`（mihomo 1.19.35、sing-box 1.14.11），地理数据取打包当时的最新版并按上游摘要校验。ad-hoc 签名。
- **内核取版本高的**：数据目录和程序旁边都有时比版本号（原来数据目录永远优先，应用升级后会被旧内核盖住）。
- **地理数据播种**：托盘启动时把包里的四个文件放进 mihomo 目录，缺失或包里更新才放。
- **再次打开应用会开窗**（`macos::on_reopen`）。
- **从临时路径运行时拒绝打开“开机启动”**。
- **新图标**（`packaging/icon.swift`）：盒子加三条声波，底色与侧栏品牌块同一组渐变。原来是 32×32 的纯蓝占位。
- `LICENSE`（GPL-3.0）与 `packaging/THIRD-PARTY.md`，都打进包里。

## 验证了什么

| 项 | 结果 |
|---|---|
| `cargo test` | 329 通过，1 忽略（改系统代理的那条） |
| `cargo clippy --all-targets`（macOS） | 无警告 |
| `CROSS_CMD=clippy scripts/check-cross.sh` | 退出码 0，只剩原有的 `sysproxy` 警告。**只是类型检查** |
| 打包 | arm64 74.0 MiB、x64 81.4 MiB；`codesign --verify --deep --strict` 通过 |
| 把 `kernels.lock` 里的摘要改错 | 脚本退出码 1，报“摘要对不上” |
| 从 dmg 装到临时目录，隔离 `HOME` 启动 | 用的是包内 mihomo；四个地理数据已播种，修改时间是上游的构建时间 |
| 含 `GEOSITE`/`GEOIP`/`IP-ASN` 规则、`geox-url` 指向死端口的订阅 | 内核起来，GeoSite 载入 110177 条，没有下载 |
| `geodata-mode: true`，用播种出的 `GeoIP.dat`，`mihomo -t` | 通过，载入 5427 条 |
| 应用在跑时 `open`（给了另一个 `HOME` 以识别新实例） | 系统报“已在运行”；托盘拉起窗口进程，类型 `Foreground` |
| 窗口开着再 `open`；关窗后再 `open` | 不多开；重新开窗 |
| 托盘进程类型 | `UIElement`（不占 Dock） |
| x64 包在 Rosetta 下 | 内核起来、监听混合端口、日志无错，`open` 能开窗 |
| 内存（arm64 包，footprint） | 托盘 16 MB，开窗后窗口进程 59 MB，关窗后托盘 16 MB；没开 TUN，不含服务 |

内核版本取舍、地理数据复制、临时路径判断各有一个表驱动单测，都先看着失败过。reopen 是系统胶水，只有上表的实测。

## 未验证

- **从安装包装 TUN 服务**（要本人输密码）。开发机上已装着 3a 时期的服务，协议号相同不会重装：要先在设置页卸载，再从装进“应用程序”的包里开 TUN。
- **下载来的 dmg 首次打开**：预期被系统拦下，要在“系统设置 → 隐私与安全性”点“仍要打开”。
- App Translocation 下拒绝开机启动只有单测；装进“应用程序”后开机启动没试。
- 托盘启动瞬间 Dock 图标会不会闪一下（打包应用缺省是普通应用，事件循环起来后才改成不占 Dock）：只量了最终类型，没盯着看。
- Intel 真机；macOS 27.3 以外的版本（`LSMinimumSystemVersion` 写 12.0 是按内核的 Go 版本要求）。

## 已知限制与欠账

- **应用升级后 TUN 服务里的 `cantabox-gui` 和内核仍是旧的**：服务只比对协议号（6c）。
- 地理数据只随应用升级更新；上游没有可钉住的版本，两次打包出的数据可能不同。
- 不签名公证；服务安装仍从用户可写路径复制（见 `macos.rs` 的 `ponytail:`）。
- 许可说明只列了内核、地理数据、Slint，Rust 依赖的清单没做（公开发布前补）。
- macOS 27 上 `hdiutil` 报弃用警告，仍能用。

## 下一步

6b：GitHub 仓库与 Actions，出 Windows、Linux 包。**推送前必须处理**：`docs/superpowers/phase1/report.md` 写着服务器 IP，历史提交里也有。
