# 第三阶段 3a 报告（TUN 服务，macOS）

日期：2026-12-22 至 12-23　平台：macOS（M4）　内核：mihomo 1.19.35、sing-box 1.14.10

设计见 `docs/superpowers/specs/2026-12-22-phase3a-tun-service-design.md`，计划见 `docs/superpowers/plans/2026-12-22-phase3a-tun-service.md`。只做 macOS；Linux（systemd + pkexec）与 Windows（SCM + 命名管道 ACL + UAC）是 3b。

## 做了什么

- `service` 子命令：root 常驻的 LaunchDaemon，只负责启动、重载、停止内核并报告状态。Unix 套接字 `/var/run/cantabox-gui.sock`（0600，属主为安装者，另检查对端 euid），JSON 行协议（`Hello/Start/Reload/Stop/Status`）。
- 服务端强制覆盖（`harden`）：日志、缓存、外部界面、控制接口地址、`listeners`/`tunnels` 等会写文件或对外监听的字段；合并键最多展开 8 层；provider 的 `path` 不分大小写检查。托盘与服务共用同一份 `STRIPPED` 表。
- 引擎：按配置内容决定内核放哪里（`wants_tun`）；开着 TUN 时服务不可用就报错，**不退回非 TUN 内核**；回退只接受 `wants_tun == Settings.tun` 的配置；托盘崩溃后凭 `run.json` 接管服务里的内核。
- 托盘菜单：“TUN 模式”开关与“卸载 TUN 服务”。第一次开 TUN 时用 `osascript … with administrator privileges` 安装，装完等服务就绪再启动；取消或失败都显示在菜单头里，设置不变。
- 中转（sing-box）仍由托盘以用户身份起，不进服务。

## 实测结论（影响设计）

### 中转进程以普通用户运行（任务 1b）

设计 §4.4 的前提：TUN 开着时 mihomo 以 root 运行，sing-box 中转仍以安装者身份运行（`auto_detect_interface` 绑物理网卡，不依赖 root）。
用 `sudo RELAY_AS_USER=1 spikes/relay/run.py <用例>` 实测（脚本只把 sing-box 降为 `SUDO_UID`，mihomo 仍是 root，脚本打印 `relay runs as uid 501`），先退出 Clash Verge：

| 用例 | 结果 |
|---|---|
| `loop-rule` | PASS：TUN 下出口 = 服务器 IP，发往服务器的连接 0 条 |
| `loop-global` | PASS：同上 |
| `udp-off-rule` | PASS：`dig` 无应答，物理网卡上没有发往 223.5.5.5 的 UDP |
| `udp-on` | PASS：`dig` 有应答，物理网卡上没有发往 223.5.5.5 的 UDP |

结论：中转不需要 root，也不需要进服务；协议不用加“角色”。

两点限制，别把它们读成更强的证据：

- 开发盘 `/Volumes/AppleDisk` 以 `noowners` 挂载，文件属主被忽略。这组结果只证明“降权后的 sing-box 能起来并转发”，**不证明** chown 逻辑（套接字、家目录属主）在真实属主下成立，那部分要在任务 11 的真机验证里看（数据目录在系统盘上）。
- `loop-*` 用例里“基线 IP”这次取到的是空串，所以 `出口 != 基线` 那半个判据空转；通过靠的是 `出口 == 服务器 IP` 且没有回环连接，前者说明流量确实经中转出去了。

### 真机验证（任务 11）

环境：macOS，托盘与内核副本放在系统盘 `/private/tmp/cbx3a`（隔离 HOME），所以套接字与服务目录的属主是真实的：套接字 `srw------- knifelf daemon`，服务目录 `root:wheel`，`bin` 755，`mihomo`/`singbox` 700。验证脚本、含凭据的手写订阅都放在会话临时目录里，没进仓库。

**第一轮（Clash Verge 在运行，不能退出）**：用手写 sing-box 订阅，`tun` 入站的 `route_address` 限定为 `1.1.1.1/32`，其余流量仍走 Clash Verge。第二轮用户把 Clash Verge 停掉后测 mihomo，并重取了干净的基线。

| 项 | 结果 |
|---|---|
| 安装 + 开 TUN（授权框） | 通过。装完立刻开 TUN 可用（就绪等待生效），约 6 秒 |
| sing-box TUN 流量走向 | 通过：连接表 `tun/tun-in`、链 `n3`；`utun` 字节数增长；路由到 `1.1.1.1` 走新 `utun` |
| mihomo 订阅 TUN（CantaBox 手写订阅，naive + snell） | 通过：root 的 mihomo + 用户身份的 sing-box 中转；`dig @1.1.1.1` 与 `@8.8.8.8` 得到 `198.18.0.x`（DNS 被劫持）；规则模式连接链 `['n3','PROXY']`，切到 snell 节点后 `['s4','PROXY']`；中转自己的连接不进 TUN，没有回环 |
| 全局模式 | 通过：`GLOBAL` 选 `n3` 后链为 `['n3','GLOBAL']`。注意 mihomo 的 `GLOBAL` 组缺省选 `DIRECT`，切到全局模式但没选节点时流量直连（mihomo 自身行为，第二阶段起就是这样，未改） |
| 开关 TUN、开着 TUN 更新订阅 | 通过。内核在用户态与 root 之间切换，中间约 3–4 秒没有 TUN |
| `kill -9` 托盘 | 通过：服务与 root 内核不受影响，新托盘凭 `run.json` 接管 |
| `kill -9` root 内核（sing-box） | 通过：服务约 4 秒内拉起；这几秒流量回落到原路径（设计 §2 已写明没有 kill switch） |
| `kill -9` 服务（sing-box） | 通过：launchd `KeepAlive` 立即重启服务，内核随之被清掉，托盘约 8 秒后重新 `Start`。**窗口至少 8 秒**，起点没记到，精确值缺失 |
| 内存（footprint） | 托盘 14 MB，中转 sing-box 17 MB，root 服务 3 MB，root mihomo（TUN 开）19 MB。第一轮只量了 RSS（托盘 58 MB、服务 6.7 MB、sing-box 55.6 MB），口径不同，不要和上面混用 |
| 另一用户连套接字 | 通过：`sudo -u nobody` 得到 `Permission denied` |
| 卸载后无残留 | 通过：plist、服务目录（含失败安装留下的空目录）、套接字、launchd 任务都没有；`utun` 列表、`scutil --dns`、系统代理、路由表（过滤 ARP/NDP 计时噪音后）与安装前的基线完全一致 |

### 真机验证发现的问题

1. **从外接卷安装会失败**：应用放在 `/Volumes/AppleDisk`（外接 APFS）时，授权框里以 root 跑的 `install` 读不了源文件，报 `Operation not permitted`（macOS 对可移除卷的隐私保护）。失败后设置不变、菜单头显示错误、用户态内核继续跑，但安装脚本已经建出空的 root 目录，而“卸载”在“未安装”状态下是灰的，界面清不掉。放在系统盘（包括 `/Applications`）没问题。后续：失败时让脚本清掉自己建的目录，或在“未安装”但目录存在时仍允许卸载。
2. **出口 IP 在这台机器上不能区分直连与代理**：不开代理时直连出口与走代理的出口一样（网络上游本身就在做代理）。所以本轮证据改用连接表的链、`utun` 流量计数和 DNS 劫持（假 IP），不靠“出口 IP ≠ 基线”。

## 未验证

- **UDP 不直连**（设计 §7 第 2 项的抓包部分）：这次只发了 NTP，TUN 下 `Timeout`、直连下 `recv failure`，这个网络上直连也不通，区分力很弱；连接表里也没抓到 UDP 条目。UDP 的证据仍是任务 1b 的 `udp-off-rule`/`udp-on`（普通用户身份的中转下通过）。
- **sing-box 订阅的 `hijack-dns` 三种写法**（订阅没有 sniff、有 sniff 没有 hijack、`{"port":53,"action":"hijack-dns"}`）：只在单测里验证引擎补规则与不重复补；真机上的 sing-box 订阅 `route_address` 限定在 `1.1.1.1/32`，没有跑全量 DNS。订阅是手写的，**未用真实面板订阅验证**。
- 真实 mihomo 订阅（真机用的是手写的 CantaBox 超集订阅）。
- TUN 下 mihomo 订阅与 sing-box 订阅互切；`kill -9` root 内核/服务只在 sing-box 内核下做了，mihomo 下走同一条代码路径但没单独验证。
- 重装时的 `bootout → bootstrap` 竞态（需要一个“过期”的服务来触发）。
- 服务停掉后“显示错误且不直连”只有单测，真机没有单独造这个状态。
- `PUT /configs` payload 绕过：设计已接受的残余风险，真机没有重测（sing-box 内核没有这个入口，mihomo 的 TUN 我没有去改配置）。
- Windows、Linux（3b）。`install_refuses_bad_user_home` 没有 `cfg(unix)`，Windows 未编译。

## 已知欠账

- 同用户的“别名炸弹”：≤16 MiB 的 YAML 别名展开可能在 `CONFIG_LIMIT` 生效前让 root 服务崩溃（launchd 会重启）；列表合并键里嵌套 `<<` 的展开语义与 Go 的 yaml 有差异（没有夹带风险，内核看到的是我们展开后的结果）；最坏展开约 8 倍的 CPU；`check_user_home` 接受含 `..` 的路径。
- 残余风险（设计 §6，已接受）：同用户下拿到控制密钥的程序可以 `PUT /configs` 的 `payload` 让 root 的 mihomo 加载任意配置；根治（服务代理控制接口）留到第四阶段评估，代码里有 `ponytail:`。
- 没有 kill switch：内核死掉到被拉起之间（实测 4–8 秒以上）流量回落到原路径。
- 只有 macOS 实现了“用服务启动内核”：3b 要在 Linux/Windows 上重做安装、授权与对端校验。
- 最终整枝 review 用的是 opus（fable 当时因额度不可用）；合并前可以再用更强的模型跑一次 `/code-review`。

## 后续修正（2026-12-23）：默认网络设置下 TUN 不可用

现象：开 TUN 后域名全解析错，内核日志里连接目标都是裸 IP（`2001::1`、Facebook 的地址等污染结果）。

根因：本阶段没有处理系统 DNS。路由器下发的 DNS（局域网地址）走直连路由，查询不进 TUN。上面的真机验证用 `dig @1.1.1.1`、`@8.8.8.8` 指定了公网服务器，正好绕开了这条路径。以后验 DNS 劫持要用不带 `@` 的 `dig` 和系统解析器（`dscacheutil -q host -a name …`），并先确认系统 DNS 是路由器下发的。

修法：服务随内核改、还原系统 DNS（`src/sysdns.rs`，设计 §4），服务协议版本升到 3（旧服务会提示重装）。单测用假的 `networksetup` 和真内核覆盖了换、还原、残留补还原；真机验证（2026-12-23，路由器下发 DNS，Clash Verge 的 TUN 关着）：开 TUN 后各网络服务的 DNS 都是 `223.5.5.5`，不带 `@` 的 `dig` 与系统解析器返回假 IP，HTTPS 访问被墙站点返回 204。**关 TUN 后的还原只有单测，没在真机上看。**
