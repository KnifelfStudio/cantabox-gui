# 第一阶段报告

日期：2026-12-22　机型：Mac16,10（M4 / 16 GB），macOS 27.3，Slint 1.19.1，release 构建（`opt-level=s`、LTO）

## 结论

**第一阶段完成了一部分，剩下的需要你动手（见"待办"）。已有结论：**

- **Slint 可以继续用（macOS 上）**：关窗后托盘进程 14 MB（目标 ≤ 50），开窗后窗口进程 38 MB（目标 ≤ 150）；用软件渲染，GPU 渲染要 108 MB。
- 托盘 + 窗口双进程、单实例、关窗即退出、窗口被杀后能重开、macOS 托盘不占 Dock 都已实现并实测。
- 兼容模式的链路本身是通的：sing-box 本地 socks + 用户名选出站 → naive / snell（按 §4 映射成 `version: 4`）都能连上真实服务器，错误密码和无认证被拒；mihomo 对 snell v5 + `userkey` 确实报错，与 §6 表一致。
- 没有被推翻的设计假设。

**待办（已按此更新 §2、§6，其余设计不变）**

1. TUN 相关三点（回环、UDP 不泄漏、fake-ip 下的 DNS）：需要你退出 Clash Verge 后运行 `sudo spikes/relay/run.py <case>`，六个 case 见 §4。
2. Snell v6：现有服务器是 v5，需要一个 v6 服务器。
3. 拼音输入法与粘贴：需要人手在窗口输入框里试（§3 清单）。
4. Windows、Linux 的内存与中文显示。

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

**未跑：需要 sudo 且要先退出 Clash Verge（它的 TUN 在运行，会冲突）**

| case | 要验证的 | 通过条件 |
|---|---|---|
| `loop-rule` | §6 第 1 点：规则模式 + `PROCESS-NAME,sing-box,DIRECT` | 出口 = 服务器 IP；没有发往服务器、链路经过 n3 的连接 |
| `loop-global` | §6 第 1 点：全局模式不看规则，只靠 `auto_detect_interface` | 同上 |
| `udp-off`、`udp-off-rule` | §6 第 2 点：节点 `udp: false` 时 UDP 必须失败而不是直连；全局模式与规则模式各测一次（审查指出：mihomo 在规则模式下遇到不支持 UDP 的节点可能跳过该规则、落到 DIRECT，全局模式不会）。若 `udp-off-rule` 泄漏，设计改为：mihomo 侧中转节点一律写 `udp: true`，由 sing-box 的 naive 出站（无 UDP-over-TCP）让 UDP 失败，即失败时不通而不是直连 | `dig @8.8.8.8` 无应答，物理网卡上抓不到发往 8.8.8.8:53 的 UDP |
| `udp-on` | `udp: true` + naive `udp_over_tcp` | `dig` 有应答，物理网卡上抓不到 |
| `tun-dns-system` | §6 第 3 点：TUN + fake-ip，sing-box 不配显式 DNS | 记录通/不通；不通则印证该点 |

运行：退出 Clash Verge 后，在仓库里 `cd spikes/relay && sudo ./run.py loop-rule`（其余同理）。脚本约 20 秒后自动恢复网络；万一中断，`sudo pkill -f spikes/relay/bin/` 可同时停掉脚本启动的 mihomo 和 sing-box（不会动 Clash Verge）；之后 `run/` 目录属主若变成 root，`sudo chown -R $USER spikes/relay/run`。

**Snell v6**：你给的 Snell 服务器是 `version=5`，所以 v6（`userkey` 在 mihomo 里能否实际连接）**未验证**，§6 表里那一行保持 [验]。
