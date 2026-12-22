# 第一阶段报告

日期：2026-12-22　机型：Mac16,10（M4 / 16 GB），macOS 27.3，Slint 1.19.1，release 构建（`opt-level=s`、LTO）

## 结论

**第一阶段大部分完成，剩下的需要你动手（见"待办"）。已有结论：**

- **Slint 可以继续用（macOS 上）**：关窗后托盘进程 14 MB（目标 ≤ 50），开窗后窗口进程 38 MB（目标 ≤ 150）；用软件渲染，GPU 渲染要 108 MB。
- 托盘 + 窗口双进程、单实例、关窗即退出、窗口被杀后能重开、macOS 托盘不占 Dock 都已实现并实测。
- 兼容模式的链路本身是通的：sing-box 本地 socks + 用户名选出站 → naive / snell（按 §4 映射成 `version: 4`）都能连上真实服务器，错误密码和无认证被拒；mihomo 对 snell v5 + `userkey` 确实报错，与 §6 表一致。
- §6 第 1 点（回环）、Snell v6、naive 的鉴权都已用真实服务器验证；第 3 点（fake-ip 下的 DNS）对 naive 没有复现；第 2 点（UDP）也已验证，但要把中转节点改成 `udp: true`，旧的 `udp: false` 设计在规则模式下会泄漏。

**待办（已按此更新 §2、§6，其余设计不变）**

1. TUN 相关三点（回环、UDP 不泄漏、fake-ip 下的 DNS）：需要你退出 Clash Verge 后运行 `sudo spikes/relay/run.py <case>`，六个 case 见 §4。
2. Snell v6：现有服务器是 v5，需要一个 v6 服务器。
3. 拼音输入法与粘贴：需要人手在窗口输入框里试（§3 清单）。
2. Windows、Linux 的内存与中文显示。
3. 本报告只在 macOS 上验证；Windows 与 Linux 上的回环、UDP、TUN 行为要在第三阶段随服务一起验证。

## 1. 内存（macOS，footprint，单位 MB）

方法：`scripts/measure-run-macos.sh [后端]`；开窗后等 30 秒再量，关窗后再等 30 秒。窗口里有每秒刷新的折线（Path）。

| 渲染器 | 仅托盘 | 开窗 30 秒（窗口进程） | 关窗 30 秒（托盘进程） |
|---|---|---|---|
| `winit-femtovg`（GPU） | 14 | 108 | 14 |
| `winit-software`（CPU） | 14 | 38 | 14 |

- 目标（§2）：关窗后 ≤ 50、开窗后窗口进程 ≤ 150。**两种渲染器在 macOS 上都达标**，软件渲染开窗少约 70 MB。
- 采用软件渲染：`ui::run` 在未设置 `SLINT_BACKEND` 时选 `winit` + `software`；去掉环境变量重测：托盘 14、开窗 38、关窗 14。
- 托盘进程（含 Slint，无窗口）只有 14 MB，关窗后内存确实全部还回去。
- 关窗后"托盘 + 服务"之和：服务第三阶段才有，届时再核对 50 MB 的合计。
- Windows、Linux：**待测**。在对应机器上用 `scripts/measure.ps1 -ProcId <pid>`（专用工作集）与 `scripts/measure.sh <pid>`（PSS）。Linux 还需系统装有 CJK 字体和 StatusNotifierItem 宿主。
- 软件渲染的取舍：流量曲线、列表这类页面够用；窗口很大或高刷新动画时 CPU 占用会高于 GPU，第四阶段做首页时要再看。

## 2. 进程与 Dock（macOS）

- 托盘进程：`lsappinfo` 显示 `type="UIElement"`，Dock 无图标。必须在事件循环启动之后再设 `Accessory`（启动前设会被 winit 改回 `Foreground`），所以启动瞬间可能有一次 Dock 闪现，肉眼未确认。
- 窗口进程：`type="Foreground"`，Dock 有图标（未打包的二进制显示通用图标）。
- 点"打开窗口"开窗；窗口已开时再点不重复开；`kill -9` 窗口后再点能重开；点关闭按钮后窗口进程退出、托盘仍在；再次启动托盘时第二个进程立即退出。托盘"退出"会一并关掉窗口。
- 托盘菜单是用 AppleScript 点的；菜单栏里图标的外观没有截图确认。

## 3. 中文显示与输入法

- [x] 中文标签显示正常（截图确认：`CantaBox 代理客户端 · 第一阶段骨架`，无缺字）。
- [ ] 拼音输入法在输入框里输入"你好"：候选框位置、上屏文字 —— **需要人手测**（自动化没有输入监控权限）。
- [ ] 粘贴中文 —— 同上。
- [ ] 输入过程不丢字；缩放窗口后布局不重叠。
- Linux：依赖系统已装 CJK 字体。

## 4. 兼容模式验证（§6）

脚本：`spikes/relay/run.py <case>`（标准库 Python；配置由脚本生成）。服务器：naive 与 snell 同在 203.0.113.1（域名解析到同一地址），所以"出口 IP == 服务器 IP"用来证明流量确实经过节点。

**已跑（不需要 root，2026-12-22）**

| case | 结果 | 说明 |
|---|---|---|
| `relay-ok` | PASS | sing-box 本地 socks（用户名 n3）→ naive 出站，出口 203.0.113.1 = 服务器 |
| `relay-auth` | PASS | 错误密码、无认证都被拒；正确密码通。§11 的"未知用户名被拒"（`auth_user` 后的 reject 规则）没有单独测，留到第二阶段写中转配置时补 |
| `dns-explicit` | PASS | 显式 DNS + `default_domain_resolver` 可连 |
| `dns-system` | 无结论 | 本机正开着 Clash Verge 的 TUN（fake-ip），系统 DNS 给出 198.18.x，但连接又被 Verge 的 TUN 接走，结果可连不能说明什么；要在 mihomo TUN 单独运行时测（`tun-dns-system`）。另外 naive 出站内置 Chromium 网络栈，服务器域名可能是它自己解析的，这点也留给 `tun-dns-system` 判断 |
| `snell` | PASS | 按 §4 映射写成 sing-box snell 出站 `version: 4` + `userkey`，服务器是 v5，能通 |
| `snell-mihomo-v5` | PASS | mihomo 1.19.35 对 snell v5 + userkey 报 `userkey is only supported on version 6`，与 §6 表一致 |

发现：本机默认出口网卡是 **en1** 不是 en0（`PHYS_IFACE` 已改；实现里不能写死网卡名，sing-box 的 `auto_detect_interface` 已经自己处理）。

**TUN 类（你在 2026-12-22 自己跑的，Clash Verge 已退出）**

| case | 结果 | 说明 |
|---|---|---|
| `loop-rule` | PASS | 规则模式 + `PROCESS-NAME,sing-box,DIRECT`：出口 203.0.113.1 = 服务器，mihomo 连接表里没有发往服务器的连接 |
| `loop-global` | PASS | 全局模式、不带 PROCESS-NAME 规则：同上。说明仅靠 sing-box 的 `auto_detect_interface` 就足以避免回环（§6 第 1 点成立），PROCESS-NAME 兜底不是必须的，可保留 |
| `tun-dns-system` | PASS | TUN + fake-ip，sing-box 不配显式 DNS，**naive 照样连得上**。所以 §6 第 3 点对 naive 出站没有复现（naive 内置 Chromium 网络栈，域名可能是它自己解析的）；snell 出站由 sing-box 自己解析，没测。结论：中转配置仍写显式 DNS（成本低，且覆盖 snell/其他由 sing-box 解析的出站），但不再把它当成"没有就连不上"的硬依赖 |
| `udp-off-rule`（旧设计：mihomo 节点 `udp: false`，规则模式） | **FAIL：真实 IP 泄漏** | 物理网卡 `en1` 上抓到发往 223.5.5.5 的 UDP，即 mihomo 在规则模式下跳过不支持 UDP 的节点、落到 DIRECT。§2 的"失败"条件被触发，**这个设计不能用** |
| `udp-off`、`udp-off-rule`（新设计：mihomo `udp: true`，sing-box 不开 UoT） | PASS（重跑，2026-12-22） | 两种模式下日志都显示该 UDP 流到了 sing-box 并被拒：`router: UDP is not supported by outbound: n3`，物理网卡上 0 个发往 223.5.5.5 的包（抓包器确实在收包：4377、172 个）。脚本当时把 macOS `dig` 超时时打印的提示行（退出码 9）误判成"有应答"，所以 case 被判 FAIL，实为脚本错误，已改成看退出码 |
| `udp-on`（mihomo `udp: true` + naive `udp_over_tcp`） | PASS（重跑，2026-12-22） | dig 有应答，物理网卡无直连包。UDP-over-TCP 可用（服务端需是 sing-box）。注：首次运行的 PASS 用了错误的应答判断，不作数，此为修正后重跑 |

**设计结论**：mihomo 侧的中转节点**一律写 `udp: true`**，让 UDP 一律送到 sing-box；naive 没开 `udp-over-tcp` 时由 sing-box 拒绝（`router: UDP is not supported by outbound`，全局模式下已有 118 条这样的日志为证），应用拿到的是失败而不是直连。§6 第 2 点与 §6 工作方式里的"`udp: false`"据此改写。**已重跑验证**（2026-12-22）：`udp-on` 有应答、`udp-off` 与 `udp-off-rule` 无应答，三者物理网卡上都没有直连的 UDP。

顺带的证据：`tun-dns-system` 那次 sing-box 日志里有 118 条 `router: UDP is not supported by outbound: n3`，即全局模式下 mihomo 即使写了 `udp: false` 也把应用的 UDP 送到了中转节点，是 sing-box 拒掉的。也就是说"naive 出站不开 UDP-over-TCP 时 UDP 在 sing-box 这一层失败"成立，全局模式失败时是关闭的、不会直连。规则模式（`udp-off-rule`）仍要验证。

发现：你的网络直连访问 api.ipify.org 不通（基线 IP 为空），所以脚本以"出口 == 服务器 IP"判定，不依赖基线。

**Snell v6（2026-12-22，新服务器 `version=6`）**：`snell-mihomo` PASS —— mihomo 1.19.35 直接连 snell v6 + `userkey`，出口 203.0.113.1 = 服务器。§6 表里"snell 版本 6 带 `userkey` → mihomo"成立，不必转给 sing-box。（注：测试时 Clash Verge 的 TUN 开着，mihomo 到服务器的那条连接可能经过 Verge；出口 IP 与服务器一致，所以不影响结论。）
