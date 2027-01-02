# CantaBoxGui

用 Rust + [Slint](https://slint.dev) 写的桌面代理客户端，支持 Windows、Linux、macOS。mihomo 与 sing-box 双内核，不带 WebView。

起因是基于 WebView 的客户端太占内存。所以这里的界面是一个独立进程：**关窗即退出进程，界面内存全部还给系统**，代理由托盘进程和内核继续跑。

![首页](docs/images/home.png)

> 截图是应用的真实界面，里面的订阅、节点和流量都是示例数据。

> 本项目为学习和研究目的开发，不提供节点或任何网络接入服务。使用时请遵守当地法律法规，详见[免责声明](#免责声明)。

## 特点

- **内存小**：macOS 上实测托盘进程约 15 MB，开窗后窗口进程约 60 MB，关窗后只剩托盘（footprint 口径，不含内核与 TUN 服务）。
- **双内核**：Clash 订阅用 mihomo，sing-box 订阅用 sing-box，内核随安装包附带，装完即用。
- **兼容模式**：订阅里有 naive 等 mihomo 不支持的节点时，自动交给 sing-box 做本地中转，策略组和规则照常使用。
- **系统代理与 TUN**：换了网络自动补设系统代理，也可以防止被别的程序改掉；TUN 由单独的系统服务负责，安装服务时要管理员授权，之后开关 TUN 不用再输密码。可以让局域网里的设备用这台机器的代理。
- **改配置不怕改坏**：每次更新、切换订阅、改设置都先经内核自检，失败就换回上一份能用的配置。
- **订阅之外自己加**：覆写文件（规则、节点、策略组、DNS）、从连接页给一条连接或一个程序加规则、单独停用某条规则、几个全局脚本和每个订阅自己的一个脚本（兼容 Clash Verge 的 `main(config, profileName)`），各有开关。
- **节点不支持的 UDP**：缺省拦截，免得带着真实 IP 直连出去；规则页可以改成给节点强制打开 UDP，或放行直连（mihomo 与 CantaBox 订阅；兜底规则本身是直连的订阅拦不住）。
- **流量隧道**：把本机（`127.0.0.1`）的一个端口原样转到指定的地址，可以指定走哪个节点或策略组（mihomo 与 CantaBox 订阅，“设置 → 网络”里管理）。
- **不开窗也够用**：在托盘里切换订阅、节点和模式，断开全部连接，复制代理环境变量，看网速；另有全局热键、开机启动、静默启动。后台出事会发系统通知：内核意外退出或起不来、订阅自动更新失败、流量快用完或快到期。
- **Linux 旁路由**：同一网络里的手机、电视等把网关和 DNS 指到这台电脑就走代理，设备上什么都不用装（[用法和限制](#linux-旁路由)）。
- **MCP 服务**：让 Claude Code、Codex 这类 AI 工具查看和操作 CantaBox（“设置 → MCP”，默认关）。只听本机端口、要带令牌；功能分 12 项单独授权，默认只有读取配置；每次调用记在本机日志里，托盘图标换成机器人几秒。
- 网页上的 `clash://`、`sing-box://`、`cantabox://` 链接可以直接导入，类型按链接选好，添加之前先问你。
- 连接（带发起连接的程序名，可按下行、上行速度排序，按协议和出口筛选）、规则、日志查看，出口 IP 查询，网站延迟与流媒体 / AI 服务解锁检测，代理页给单个节点测下载网速（用 Cloudflare 的测速端点，会消耗代理流量）。
- 应用、内核、地理数据都能在应用里更新；新版应用起不来会自动换回旧的。打开窗口时查一次应用新版本，有的话在侧栏左下角提醒，点开能看更新内容再决定装不装。
- 备份与恢复，可以定时存在本地并传到 WebDAV。
- 亮色 / 暗色 / 跟随系统，中文 / 英文（默认跟随系统语言）。

## 和 Clash Verge 对比

在云端 Linux 上用两边的正式安装包实测，每种配置 5 次，取中位数。

![内存：关掉窗口后 CantaBox 18 MB，Clash Verge 默认 650 MB，省内存渲染 340 MB，开轻量模式 175 和 150 MB](docs/images/perf-memory.svg)

![打开速度：冷启动 CantaBox 0.14 秒，Clash Verge 默认 2.87 秒，省内存渲染 1.36 秒；从托盘重新打开 CantaBox 0.09 秒，Clash Verge 0.04 和 0.03 秒](docs/images/perf-startup.svg)

![CPU：开着窗口没有流量时 CantaBox 0.4%，Clash Verge 省内存渲染 2.8%](docs/images/perf-cpu.svg)

![体积：安装包 CantaBox 62 MB，Clash Verge 106 MB](docs/images/perf-size.svg)

![内核内存：三种配置在 72 到 78 MB 之间；关掉窗口后 CantaBox 剩 1 个进程，Clash Verge 有 3 个](docs/images/perf-kernel.svg)

> 测试时间 2026-12-27，CantaBox 0.3.0 对 [Clash Verge Rev](https://github.com/clash-verge-rev/clash-verge-rev) 2.6.0。机器是 Ubuntu 24.04，4 核 16 GB，没有显卡，结果不代表 macOS 和 Windows。两边用同一份示例订阅（60 个节点、3000 条规则）、同样大小的窗口和 mihomo 1.19.35，系统代理和 TUN 都关着；内存是各进程 PSS 之和，Clash Verge 的系统服务没有装，也没有算进去。省内存渲染那组有一次从轻量模式打开时窗口没出来，这一项按其余 4 次算。
>
> 没有显卡时，Clash Verge 默认的渲染方式靠 CPU 模拟显卡，内存和 CPU 都偏高，所以 CPU 图里没有画它。“省内存渲染”是设了 `WEBKIT_DISABLE_DMABUF_RENDERER=1`，在这台机器上对它最有利。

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
| CantaBox | Clash 配置的超集，可以多写 naive、带 `userkey` 的 snell 节点（[格式说明](docs/subscription-format.md)） | mihomo，需要时加 sing-box 中转 |

订阅地址、节点链接和本地配置文件都能导入。节点链接可以直接粘贴一条，也可以是订阅地址或本地文件给出的链接列表（明文或 base64）：

- 认得 `ss`、`ssr`、`vmess`、`vless`、`trojan`、`hysteria`、`hysteria2`（`hy2`）、`tuic`、`anytls`、`socks`、`naive`、`snell`。认不出的跳过，订阅页写着跳过了几条；一份最多 1 万个节点。
- 类型选 mihomo 或 CantaBox，拿到链接列表后两者处理一样：naive 和 snell v4–v6 节点自动交给 sing-box。sing-box 类型读不了节点链接。
- 链接里没有分流规则，这里配上一套：局域网和大陆直连，其余走代理。
- 网页上点开的导入链接（`clash://` 等）只能导入订阅地址，不能直接塞节点链接。

## 安装

安装包在 [Releases](https://github.com/KnifelfStudio/cantabox-gui/releases) 页。安装包没有签名，系统会拦一次：

- **macOS**（dmg，arm64 / x64）：首次打开被拦下后，到“系统设置 → 隐私与安全性”点“仍要打开”。
- **Windows**（安装程序或绿色版，x64 / arm64）：SmartScreen 提示时点“更多信息 → 仍要运行”。
  - 安装程序（`-setup.exe`）：可以选装到哪；升级装回原处，要换地方先卸载。
  - 绿色版（`-portable.zip`）：不用安装，解压后运行 `cantabox-gui.exe`。设置和订阅存在同一个文件夹的 `data` 里，和安装版各用各的，两份不能同时运行。
    - 用“本地文件”添加订阅时，放在这个文件夹里的文件按相对路径记下，整个文件夹挪走照样能更新。
    - 升级要自己下载新的，退出应用后解压覆盖。别先删旧文件夹，`data` 会跟着没了。
    - 从 0.2.5 的绿色版升级：它的数据在 `%APPDATA%\cantabox-gui`，要接着用就先退出应用，把里面的内容复制到 `data`。
    - 不用了：先在设置里卸载 TUN 服务、取消关联链接、关掉开机启动，再删文件夹。
    - `data` 里有订阅地址等私密内容。放在 U 盘或 `D:\` 这类地方时，这台电脑上的其他用户也可能读得到。
- **Linux**（deb 或 AppImage，x64 / arm64）：需要 glibc 2.35 以上。GNOME 要装 AppIndicator 扩展才有托盘；没有托盘时，再次启动应用即打开窗口。

### 平台验证情况

| 平台 | 现状 |
| --- | --- |
| macOS | 在 Apple Silicon 上开发和验证；Intel 包只在 Rosetta 下跑过 |
| Windows、Linux | 在真机上验证过 |

### 已知限制

- **没有断网保护（kill switch）**：开着 TUN 时，内核重启的那段时间流量不经代理、直接连出。会重启内核的操作：换到另一种订阅类型，改端口、局域网或 TUN 开关，增删流量隧道，更新内核，以及 sing-box 订阅的内容有变化（包括自动更新）。mihomo 与 CantaBox 订阅的日常更新是热重载，不会断。内核崩溃或起不来时也是直接连出，直到它恢复。旁路由下的设备不在此列：内核不在时它们是断网。
- **macOS 上认不出程序**：系统按进程过滤套接字表，由应用起的内核只看得到自己的连接，所以不开 TUN 时连接页不显示程序名，“此程序”不可用，按程序写的规则不会命中。开 TUN（内核由系统服务运行）的情况没有实测。Linux、Windows 不受这条限制。
- **自动代理（PAC）**：开系统代理时会把系统里原有的 PAC 地址收起来，关掉时放回。不处理“自动发现代理”（WPAD）。

## Linux 旁路由

让同一网络里的手机、电视、游戏机走这台 Linux 电脑的代理。设备的 TCP、UDP 和 DNS 都经过内核，按订阅的规则分流。只做“设备把网关指过来”这一种，不做 DHCP、拨号和 NAT，也要登录到桌面、开着应用。

1. 给这台电脑设一个固定的局域网 IP（在主路由上绑定，或在系统的网络设置里手动填），地址一变，设备那边就断了。
2. 打开“设置 → 网络 → 作为旁路由”。TUN 会一起打开，第一次要管理员授权安装服务。有多块网卡时，再选接着这些设备的那块。
3. 在设备的网络设置里改成手动，**网关和 DNS 都填**页面上显示的地址，IP 和子网掩码照原样。

旁路由只在虚拟机的网络命名空间里验证过，还没有在真实的设备和路由器上试过。

限制：

- **内核没在跑时，这些设备上不了网**，不会悄悄改成直连。重启内核、重装服务、应用内升级的那一会儿也一样。关掉旁路由或 TUN、退出应用（注销、关机也算）、卸载 TUN 服务时，系统恢复原样。
- 开机到应用把内核起好之前还没有拦截。本来就开着转发的机器（比如装了 Docker），这段时间设备会直连。
- 恢复一份没有当前订阅的备份会停用代理，旁路由一并还原。
- 只停掉服务、没有卸载时（例如 `systemctl stop cantabox-gui`），拦截会留着，关开关撤不掉。重启电脑、卸载服务，或重装服务后重新打开应用可以恢复。
- **IPv6 不接管**。主路由在给设备分配 IPv6 时，设备的 IPv6 流量不经过这台电脑（页面上会提示），要让它走代理请在主路由上关掉 IPv6。
- **防火墙**：应用不改防火墙，这部分也没有在装了防火墙的机器上实测过。页面提示转发被挡时（Docker、ufw、firewalld 等），设备的 UDP 会不通；设备连不上时，检查防火墙有没有放行局域网网卡的转发和入站。
- 开旁路由会打开系统的转发。别的网卡那边的设备出不了公网、也用不了代理，但它们自己加了路由的话，能经这台电脑访问局域网。
- 内核做重定向用的监听端口是随机的，开在所有网卡上（内核本身的做法）。
- systemd-networkd 重启或重新配置网卡时可能删掉拦截规则，服务每 10 秒补一次。
- sing-box 订阅在旁路由下不开局域网代理端口；mihomo 和 CantaBox 订阅的局域网代理端口只开在选定的网卡上。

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

## 贡献者

感谢提交 PR 的朋友：

<a href="https://github.com/BIMiracle"><img src="docs/images/contributors/BIMiracle.svg" width="64" height="64" alt="BIMiracle" title="BIMiracle"></a>

## Star 趋势

<a href="https://star-history.com/#KnifelfStudio/cantabox-gui&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=KnifelfStudio/cantabox-gui&type=Date&theme=dark">
    <img alt="Star 趋势图" src="https://api.star-history.com/svg?repos=KnifelfStudio/cantabox-gui&type=Date">
  </picture>
</a>

## 免责声明

- CantaBoxGui 是一个通用的代理客户端，为学习和研究网络技术而开发、分享。
- 本项目**不提供任何代理节点、订阅或网络接入服务**，也不推荐任何服务商。节点和订阅需要使用者自行准备。
- 请遵守所在国家和地区的法律法规，不得用于任何违法用途。
- 本项目按 [GPL-3.0](LICENSE) 发布，**不附带任何担保**。使用者对自己的使用行为及其后果自行负责。

## 许可证与致谢

[GPL-3.0](LICENSE)。安装包另带 [mihomo](https://github.com/MetaCubeX/mihomo)、[sing-box](https://github.com/SagerNet/sing-box) 和 [meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat)，解锁检测的判定方法移植自 [Clash Verge Rev](https://github.com/clash-verge-rev/clash-verge-rev)。完整清单见 [`packaging/THIRD-PARTY.md`](packaging/THIRD-PARTY.md)。
