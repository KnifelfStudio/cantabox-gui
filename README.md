# CantaBox

用 Rust + [Slint](https://slint.dev) 写的桌面代理客户端，支持 Windows、Linux、macOS。mihomo 与 sing-box 双内核，不带 WebView。

起因是基于 WebView 的客户端太占内存。所以这里的界面是一个独立进程：**关窗即退出进程，界面内存全部还给系统**，代理由托盘进程和内核继续跑。

![首页](docs/images/home.png)

> 截图是应用的真实界面，里面的订阅、节点和流量都是示例数据。

## 特点

- **内存小**：macOS 上实测托盘进程约 15 MB，开窗后窗口进程约 60 MB，关窗后只剩托盘（footprint 口径，不含内核与 TUN 服务）。
- **双内核**：Clash 订阅用 mihomo，sing-box 订阅用 sing-box，内核随安装包附带，装完即用。
- **兼容模式**：订阅里有 naive 等 mihomo 不支持的节点时，自动交给 sing-box 做本地中转，策略组和规则照常使用。
- **系统代理与 TUN**：换了网络自动补设系统代理，也可以防止被别的程序改掉；TUN 由单独的系统服务负责，安装服务时要管理员授权，之后开关 TUN 不用再输密码。可以让局域网里的设备用这台机器的代理。
- **改配置不怕改坏**：每次更新、切换订阅、改设置都先经内核自检，失败就换回上一份能用的配置。
- **订阅之外自己加**：覆写文件（规则、节点、策略组、DNS）、从连接页给一条连接加规则、单独停用某条规则、几个全局脚本（兼容 Clash Verge 的 `main(config, profileName)`），各有开关。
- **不开窗也够用**：在托盘里切换订阅、节点和模式，断开全部连接，复制代理环境变量，看网速；另有全局热键、开机启动、静默启动。
- 网页上的 `clash://`、`cantabox://` 链接可以直接导入，添加之前先问你。
- 连接、规则、日志查看，出口 IP 查询，网站延迟与流媒体 / AI 服务解锁检测。
- 应用、内核、地理数据都能在应用里更新；新版应用起不来会自动换回旧的。
- 备份与恢复，可以定时存在本地并传到 WebDAV。
- 亮色 / 暗色 / 跟随系统，中文 / 英文。

## 界面

| 代理 | 订阅 |
| --- | --- |
| ![代理页](docs/images/proxies.png) | ![订阅页](docs/images/subscriptions.png) |

| 连接 | 测试（亮色主题） |
| --- | --- |
| ![连接页](docs/images/connections.png) | ![测试页](docs/images/test-light.png) |

## 订阅类型

添加订阅时选类型，每个订阅记住自己用哪个内核。

| 类型 | 内容 | 内核 |
| --- | --- | --- |
| mihomo | Clash 配置 | mihomo |
| sing-box | sing-box 配置 | sing-box |
| CantaBox | Clash 配置的超集，可以多写 naive、带 `userkey` 的 snell 节点（[格式说明](docs/superpowers/specs/2026-12-21-cantabox-gui-design.md)第 5 节） | mihomo，需要时加 sing-box 中转 |

订阅地址和本地配置文件都能导入。

## 安装

安装包在 [Releases](https://github.com/KnifelfStudio/cantabox-gui/releases) 页。安装包没有签名，系统会拦一次：

- **macOS**（dmg，arm64 / x64）：首次打开被拦下后，到“系统设置 → 隐私与安全性”点“仍要打开”。
- **Windows**（安装程序，x64 / arm64）：SmartScreen 提示时点“更多信息 → 仍要运行”。可以选装到哪；升级装回原处，要换地方先卸载。
- **Linux**（deb 或 AppImage，x64 / arm64）：需要 glibc 2.35 以上。GNOME 要装 AppIndicator 扩展才有托盘；没有托盘时，再次启动应用即打开窗口。

### 平台验证情况

| 平台 | 现状 |
| --- | --- |
| macOS | 在 Apple Silicon 上开发和验证；Intel 包只在 Rosetta 下跑过 |
| Windows、Linux | **没有在真机上验证过**：只在 CI 上跑过单元测试和装包、启动、应用内升级、卸载。界面、系统代理、TUN 授权都没有人看过 |

## 从源码构建

需要较新的稳定版 Rust（edition 2024）。Linux 另需 `libfontconfig1-dev`。

```sh
cargo build --release
```

自己构建的程序不带内核，用环境变量指定 mihomo 和 sing-box 的位置，或者把它们和可执行文件放在同一目录：

```sh
CANTABOX_MIHOMO=/path/to/mihomo CANTABOX_SINGBOX=/path/to/sing-box cargo run --release
```

打安装包用 `scripts/package-{macos,linux,windows}.sh`，内核版本固定在 [`packaging/kernels.lock`](packaging/kernels.lock)。

测试与检查：

```sh
cargo test
cargo clippy --all-targets
scripts/check-cross.sh   # 对 Linux、Windows 目标做类型检查
```

## 文档

- [设计文档](docs/superpowers/specs/2026-12-21-cantabox-gui-design.md)
- 各阶段的实测报告在 [`docs/superpowers/`](docs/superpowers) 下，记着哪些验证过、哪些没有。

## 许可证与致谢

[GPL-3.0](LICENSE)。安装包另带 [mihomo](https://github.com/MetaCubeX/mihomo)、[sing-box](https://github.com/SagerNet/sing-box) 和 [meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat)，解锁检测的判定方法移植自 [Clash Verge Rev](https://github.com/clash-verge-rev/clash-verge-rev)。完整清单见 [`packaging/THIRD-PARTY.md`](packaging/THIRD-PARTY.md)。
