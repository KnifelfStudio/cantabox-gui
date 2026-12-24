# 第三阶段 3a：macOS TUN 服务设计

日期：2026-12-22　状态：待审批　上位文档：`2026-12-21-cantabox-gui-design.md` §7、§8、§12

标记同主设计文档：**[定]** 用户说过的，**[提]** 我的决定，可改，**[验]** 要实测的。

## 1. 目的

让 CantaBox 能日常替换 Clash Verge 的 TUN：开 TUN 要 root，所以装一个常驻的 root 服务，托盘（用户权限）通过它启动、重载、停止内核。第一约束不变：关窗后内存全部还给系统，托盘与服务两个进程之和不超过 50 MB。

本阶段只做 macOS **[定]**。Linux（systemd + pkexec）与 Windows（SCM + 命名管道 ACL + UAC）拆成 3b，等有机器再做；非 macOS 平台沿用 `macos.rs` 的做法给空实现，调用处不写 `cfg`。

## 2. 目标、非目标、做成这样就算失败

**目标**

- 一次管理员授权装好服务，之后开关 TUN、切订阅、更新订阅、唤醒后重启内核都不再弹密码。
- mihomo 订阅、CantaBox 订阅（含兼容模式）、sing-box 订阅都能开 TUN。
- 主设计文档 §8 的检查全部落地，并有测试覆盖。
- 2b-A、2b-B 报告里推迟到本阶段的验证补完：TUN 下 UDP 不泄漏、中转进程以用户身份运行不回环、sing-box 当主内核开 TUN。

**非目标**

- Linux、Windows（3b）。签名与公证（第六阶段）。
- 多用户机器：服务、套接字、plist 全机唯一，只属于安装它的那个用户。套接字属于安装者且 0600，其他用户连接时被系统拒绝（`PermissionDenied`），托盘据此显示“服务属于其他用户”，不提供接管，也不允许重装抢走。
- 完整设置页（第四阶段）。本阶段入口只有托盘菜单。
- 服务端代理控制接口、过滤写操作（见 §6 残余风险；第四阶段随窗口一起评估）。
- 内核更新流程（第五阶段）。现在换内核 = 重新安装服务。

**失败条件（即使能跑）**

- TUN 已开，但服务挂了、装失败或被卸载时，流量悄悄直连。必须显示错误，系统代理照旧关掉，不自动退回非 TUN。
  注意这里没有断网保护（kill switch）：TUN 内核死掉后，`tick` 把它重启之前（重启顺利时约 10 秒；重启失败则按 60 秒一次重试，期间一直直连，错误可见）系统直接发流量；服务没了就一直直连。代码保证的是这件事可见（状态头）且系统代理被关掉，不保证期间不直连（真机环节实测）。
- 服务运行了不在它自己目录里的程序，或其他用户能连上它。
- 卸载或崩溃后留下 `utun` 网卡、路由、DNS 改动、LaunchDaemon、套接字或服务目录。
- 日常使用中反复弹密码。

## 3. 方案

| 方案 | 结论 |
|---|---|
| **A. 一次授权安装常驻 LaunchDaemon，托盘经套接字指挥（选定）** | 唯一同时满足“不反复弹密码、不给本机程序白送 root、现在就能做”的做法 |
| B. 每次开 TUN 用 osascript 弹密码起 root 内核 | sing-box 订阅每次更新都要停旧起新，唤醒后重启也一样，密码框反复弹；排除 |
| C. 给内核加 setuid root | 本机任何程序都能以 root 用任意配置跑它；排除 |
| D. SMAppService / SMJobBless | 需要签名的 `.app`，签名在第六阶段；排除 |
| E. 服务里放完整引擎（订阅、脚本、中转都在 root 下） | 攻击面大，违背 §7“服务只负责启动、重载、停止内核和报告状态”；排除 |

## 4. 设计

### 4.1 进程与安装

```
托盘（用户）── Unix 套接字，对端 euid 必须等于安装者 ──► 服务（root，LaunchDaemon）──► mihomo / sing-box（root，带 TUN）
   └─ 兼容模式的 sing-box 中转仍由托盘以用户身份起 [验]
```

**先做一个小验证再写服务**：用现有 `spikes/relay` 的 TUN 用例，root 跑 mihomo、sing-box 中转用普通用户身份（`sudo -u`）跑，确认不回环、UDP 不直连。这条决定协议要不要带“角色”（让服务也托管中转）。验证失败就停下来回来讨论，不自行扩展协议。

均为 **[提]**：

| 项 | 值 |
|---|---|
| 服务目录 | `/Library/Application Support/CantaBox/`，root:wheel 0755，`bin/` 下放 `cantabox-gui`、`mihomo`、`sing-box`（0755）；`mihomo/`、`singbox/` 是内核家目录（0700，放配置、缓存、日志；与同名二进制分开放） |
| plist | `/Library/LaunchDaemons/io.cantabox.gui.service.plist`，`ProgramArguments` 为 `<目录>/bin/cantabox-gui service --owner-uid <uid>`，`RunAtLoad` + `KeepAlive`，stderr 写 `/var/log/cantabox-gui-service.log` |
| 套接字 | `/var/run/cantabox-gui.sock`，服务创建后 chown 给安装者、0600；连接后再用 `peer_creds().euid()` 核对（interprocess 已有，不加依赖） |
| 常驻 | 空闲时只占几 MB；不做 launchd 按需启动（要额外 FFI） |

- `service` 子命令必须 root 才运行（euid ≠ 0 退出码 2）；`parse_mode` 其他未知参数照旧报错。
- 安装 = 托盘用 `osascript … with administrator privileges` 执行一段内嵌的 shell（命令行内联，不落临时文件，避免被同用户进程在授权后替换）：建目录、复制本程序与两个内核（`CANTABOX_MIHOMO` / `CANTABOX_SINGBOX` / 同目录 / 数据目录 `bin` 三处找，同现有 `find_binary`）、复制用户 mihomo 目录里除 `candidate.yaml`、`good.yaml`、日志和 `cache.db` 之外的全部文件，即地理数据与 provider 缓存（第六阶段随包附带前，避免 root 内核首次启动要联网下载，也避免 GitHub 不通时规则集是空的）；`cache.db` 不复制（正在被运行中的内核写，节点选择由托盘按订阅重写）；sing-box 的远程规则集缓存在 `cache.db` 里，不复制，首次启动自己下载、写 plist、`launchctl bootout` 后 `bootstrap`。重复执行 = 升级/重装。
- 卸载 = 同样方式执行：`bootout`、删 plist、删服务目录与套接字。服务退出时 launchd 会清掉它名下的子进程，所以内核随服务一起停。
- 授权对话框的提示文字写明“安装 TUN 服务（常驻系统服务，仅用于启动内核）”。取消 = 设置不变、报错。
- ponytail: 信任前提是**安装那一刻用户账户是干净的**。安装脚本从用户可写路径复制本程序（`current_exe`）、内核（`CANTABOX_MIHOMO` / `CANTABOX_SINGBOX` 指的——同用户进程用 `launchctl setenv` 就能设——或数据目录 `bin/`）与用户 mihomo 家目录：用不着抢时间窗，用户授权时这些路径上是什么，就以 root 安装、以 root 运行什么，每次重装都重新打开这个口子。这与同用户恶意程序自己弹一个一模一样的管理员授权框等价，第六阶段代码签名之前挡不住；装好之后由 root 所有的 `bin/` 守住边界（服务只运行那里的内核）。升级路径：第六阶段随包附带并签名后只从签名过的包里复制（或安装前校验摘要）。

### 4.2 服务协议

一行一个 JSON，请求与应答各一行，不带令牌（身份靠套接字权限 + euid）。应答里的错误是纯文本，内核启动失败时附日志末尾几行。

| 请求 | 服务做的事 |
|---|---|
| `Hello` | 返回协议版本与应用版本。托盘发现版本不符就提示“服务需要重新安装”，不硬连 |
| `Start { flavor, config, port, secret }` | 强制覆盖（§5）→ 写入自己家目录（0600）→ 自检（`mihomo -t` / `sing-box check`，用服务目录里的内核）→ 停掉在跑的 → 起新内核 → 等控制接口应答 → 返回 pid |
| `Reload { config }` | 仅 mihomo：同样强制覆盖 + 自检，再由服务自己对本机控制接口发 `PUT /configs`（路径在它自己的家目录里）。sing-box 没有可用热重载，托盘改发 `Start` |
| `Stop` | 停内核 |
| `Status` | 在跑与否、种类、pid、控制端口（不含密钥） |

- 请求行超过 64 MiB 直接断开 **[提]**（root 进程不能被同用户程序灌爆内存）；同一时刻只处理一个请求（`Hello` 除外：它不碰内核状态，`Start` 要等内核起来最长约 30 秒，不能让状态探测跟着卡住）。
- 内核只会是服务目录里的二进制，由服务自己 `spawn`，`env_clear` 后只设 `HOME`。
- 控制端口与混合端口必须 ≥ 1024（root 能绑特权端口）。
- 服务只管一个内核；`Start` 先停旧再起新。服务崩溃时 launchd 会连子进程一起清掉，托盘的看护发现内核没了就重新 `Start`，服务本身不拉起内核。
- ponytail: 托盘被杀且不再重启（如用户注销）时，root 内核会继续运行并保持 TUN；与 §7“托盘崩溃时内核继续跑”一致。要在注销时停掉，就让服务看登录会话。

### 4.3 引擎与内核层

接缝只有一处：`Kernel` 多一种“由服务运行”的后端，位置由配置内容决定。

- `config::wants_tun(flavor, body)`：mihomo 看 `tun.enable`，sing-box 看有没有 `tun` 入站。配置就是真相，所以 `restore_good` 回退时按上一份好配置自己的内容决定放在哪，不会把含 TUN 的配置交给用户权限去起。
- `Kernel::spawn / reload / adopt / stop` 按位置分流：用户位置走现有代码；服务位置把配置**内容**发给服务。`Engine::try_apply` 里 `running` 的判断多一条“当前内核的位置等于想要的位置”，不等就走“停旧起新”的现有路径（同 mihomo ↔ sing-box 订阅切换），所以开关 TUN 会让代理断一两秒 **[定]**（root 与非 root 不能热切换）。
- 中转 sing-box 永远在用户位置。
- `Settings.tun: bool`（默认 false）。`RunInfo.service: bool`：托盘崩溃重启后接管靠 run.json 里的随机密钥（API 应答即证明是它），与现在一样；变的只有停止：用户态杀不了 root 进程，必须发 `Stop`。托盘启动时如果服务报告有内核在跑，而 run.json 接管不上（文件丢了），就发 `Stop` 清掉孤儿。
- **失败时留下什么**（一条规则）：`restore_good` 只接受与 `Settings.tun` 一致的好配置，即 `wants_tun(good) == Settings.tun`。
  - `tun` 为真而服务不可用（没装、没响应、版本不符）、`harden` 或内核起不来：没有合格的好配置可恢复，什么都不跑，错误显示在托盘状态行，系统代理关掉，60 秒重试，**不自动退回非 TUN**。
  - 用户点开关触发的失败，同 `activate`：把 `Settings.tun` 改回原值，再按改回后的设置恢复上一份好配置（开失败 → 回到非 TUN 的旧内核；关失败 → 回到旧的 TUN 配置）。界面上开关回到原状，错误可见，不算“悄悄退回”。
  - 订阅更新、60 秒重试等后台触发的应用不改 `Settings.tun`，所以走第一种。
- `Status` 加 `tun`（设置值）与 `service`（未安装 / 已安装 / 需要重装）。

### 4.4 TUN 配置（托盘侧生成，`config.rs`）

- **mihomo**：`tun` 只保留订阅里的 `stack`、`mtu`、`dns-hijack`、`route-address`、`route-exclude-address`、`strict-route`，其余丢掉；`dns-hijack` 订阅没写时缺省 `[any:53]`（Clash Verge 的默认值，第一阶段 TUN 用例也这样写；没有它，fake-ip 下应用的 DNS 查询进不了 mihomo）；强制 `enable: true`、`auto-route: true`、`auto-detect-interface: true`；`stack` 缺省 `system`（第一阶段实测用的）。`dns` 没启用时写入缺省 fake-ip DNS（§4，取值同 `spikes/relay` 里已验证的）。有中转节点时在规则最前面加 `PROCESS-NAME,sing-box,DIRECT`（Windows 上是 `sing-box.exe`；兜底，主要靠 `auto_detect_interface`；2b-A 推迟到此）。
- **sing-box**：入站 = 本地 mixed + `tun`（`address`、`auto_route: true`，订阅自带的 `tun` 入站只沿用白名单字段）；`route.auto_detect_interface: true`；没有 `hijack-dns` 规则就在 `route.rules` 最前面补一条 `{"port": 53, "action": "hijack-dns"}`（2026-12-24 更正：原来写的 `protocol: dns` 要前面有 sniff 才认得出来，放在第一条实测永远不命中）。**[验]** 没用真实订阅验过。
- 关 TUN 时 mihomo 订阅自带的 `tun` 仍强制关闭（现有行为不变）。

### 4.5 托盘入口

菜单加：“TUN 模式”（勾选，对应 `Settings.tun`）、“卸载 TUN 服务”（已安装时显示）。开 TUN 时服务没装就先走安装（弹系统授权框，线程里等，不卡菜单）；取消则设置不变。卸载时先把 TUN 关掉（内核回到用户位置）再删服务，服务已死也能卸载。IPC 加 `SetTun(bool)`、`UninstallService`，供第四阶段窗口使用。

## 5. 服务端强制覆盖（§8 要求，服务不信调用方）

纯函数 `harden(flavor, config, port, secret) -> Result<String, String>`，服务与测试都调它。

**mihomo（YAML）**

| 处理 | 字段 |
|---|---|
| 删除 | 现有 `STRIPPED` 全部，加 `listeners`、`tunnels`、`dns.listen`（root 能绑 53）、`ss-config`、`vmess-config`、`tuic-server`（实测它们按配置里的地址开监听，不受 `bind-address` 约束）；`STRIPPED` 本身也补上这三项以及 `listeners`、`tunnels`，托盘与服务共用，所以不开 TUN 时托盘也不再放行订阅自带的这些监听（行为变化，订阅自定义的 `listeners` 不再生效）；`geox-url`、`geo-auto-update`、`geo-update-interval`（2026-12-24） |
| 强制 | `external-controller` = `127.0.0.1:<port>`、`secret`、`allow-lan: false`、`bind-address: 127.0.0.1`、`ntp.write-to-system: false`（实测它真的会改系统时间，见 §6） |
| 校验，不合格整份拒绝 | `mixed-port`、控制端口 ≥ 1024；`proxy-providers` / `rule-providers` 的 `path` 必须是不含 `..` 的相对路径（键名按不区分大小写匹配：实测 mihomo 把 `Path`、`PATH` 也当作 `path`），通过后除了 `type: file` 的一律去掉 `path`（2026-12-24：相对路径也能指到服务自己的 `candidate.yaml`，见主设计 §4）；YAML 合并键 `<<` 先展开（嵌套的、链式模板逐层展开，最多 8 遍）、展开后仍有的 `<<` 与任何 YAML 标签一律拒绝（内核的 Go 解析器会把它们重新展开，带回已删除的字段）。托盘生成配置时同样先做这一步；`easytier` 节点、用了 `override-expr` 的 `proxy-providers`（2026-12-24，见主设计 §4） |
| 并入 | 每个 `proxy-providers` 的 `exclude-type` 加上 `easytier` |
| 白名单 | `tun` 按 §4.4 |

**sing-box（JSON）**：复用 `build_singbox` 的同一套检查，抽成一个共用函数让托盘与服务都调：顶层白名单、`tor` 出站与 wireguard 以外端点拒绝、`ntp.write_to_system`、`log.output`、`cache_file.path`、字段名大小写与非 ASCII 整份拒绝（2b-B 实测 sing-box 键名不区分大小写）。入站由服务重建：只允许 `tun`（白名单字段）与 `mixed`（强制 `127.0.0.1`、端口 ≥ 1024）；`clash_api` 强制为 `127.0.0.1:<port>` 与随机密钥。有 wireguard 端点时，`route.rules` 第一条强制为按端点 tag 拒绝入向（2026-12-24）。

## 6. 已实测的事实与残余风险

2026-12-22，macOS，mihomo 1.19.35（用户权限，同样的检查在 root 下一样适用）：

- `mihomo -t` 在非 root 下对 `tun.enable: true` 的配置通过，所以托盘仍可先做一次自检。
- `PUT /configs` 的 `path`、`proxy-providers.*.path` 指到家目录之外会被 mihomo 自己拒绝（`path is not subpath of home directory or SAFE_PATHS`），相对路径同样被拒。
- **但 `PUT /configs` 的 `payload` 字段能塞进整份新配置，完全绕过上面的检查**：实测额外开了 `socks-port` 并监听 `*`，`ntp.write-to-system: true` 生效（日志 `sync system time is true`）。

所以主设计文档 §8 的残余风险比写的大：同用户下任何能读到控制密钥的程序（密钥在 0600 的 `run.json`，也经套接字交给窗口），都能让 root 的 mihomo 加载任意配置（监听任意地址、改系统时间、改路由），但读写范围仍被 mihomo 限制在服务家目录内，不能执行任意程序或读写任意文件（这句只在装好之后成立；安装时的前提见 §4.1）。sing-box 的控制接口没有这个入口（`PUT /configs` 是空操作，`PATCH` 只改模式）。

**[提] 本阶段接受这个风险**：它的前提是同用户已有恶意程序，而该程序此时本来就能读用户的订阅与密钥；根治要让服务代理控制接口并过滤写操作（`/configs`、`/restart`、`/upgrade`、`/configs/geo`；WebSocket 要透传），工作量与窗口使用 API 的方式绑定，放到第四阶段评估。代码里留 `ponytail:` 并写进报告。

## 7. 验证

**自动化（普通用户、临时目录与临时套接字，不开 TUN）**：服务的协议往返、`harden` 对 §5 每个字段、对端 euid 不符被拒、`Start` 失败返回日志、`Stop` 后接管失败；引擎层“位置不同 → 停旧起新”“服务不可用 → 报错且不退回非 TUN”“回退按配置内容选位置”“run.json 接管 + 经服务停止”。真实内核不在时跳过，同现有做法。

**手动（需要你配合）**：先退出 Clash Verge；安装与卸载各点一次系统授权框；真实 naive 服务器在 `spikes/relay/local.env`。开 TUN 会接管本机网络，每次测试前我先告诉你。

| # | 项目 |
|---|---|
| 0 | **最先做**：中转以用户身份运行的小验证（见 §4.1） |
| 1 | mihomo 订阅 TUN：出口 IP 是代理、规则/全局两种模式、DNS 不泄漏。用你自己的真实 mihomo 订阅（你在应用里添加，地址不进仓库） |
| 2 | CantaBox 订阅 naive 节点 + TUN：不回环；中转进程以用户身份起也能用 `auto_detect_interface`；物理网卡抓包确认 UDP 失败而不直连 |
| 3 | sing-box 订阅 TUN：补不补 `hijack-dns`、出口 IP。没有真实 sing-box 订阅就用手写本地订阅，报告里标明“未用真实面板订阅验证” |
| 4 | 开关 TUN、TUN 下切订阅类型（mihomo ↔ sing-box）、更新订阅 |
| 5 | `kill -9` 托盘后接管；`kill -9` 内核后被拉起；`kill -9` 服务后 launchd 拉起且内核随之被清掉、托盘重新 `Start`；服务停掉时显示错误且不直连 |
| 6 | 卸载后无残留：plist、服务目录、套接字、`utun`、路由（`netstat -rn` 前后对比）、系统 DNS（`scutil --dns` 前后对比） |
| 7 | 内存：托盘 + 服务空闲 footprint，以及开 TUN 后 |
| 8 | 另一个用户（`sudo -u nobody`）连不上套接字 |

## 8. 留给实现者

协议字段的具体命名、`tun` 白名单里每个键的取舍、缺省 DNS 的取值、超时与重试、osascript 引号转义、安装脚本放哪个文件、`harden` 放 `config.rs` 还是新模块、测试怎么把引擎指向临时服务（建议像 `ProxyFn` 一样注入）。

## 9. 对主设计文档的改动（审批后落地）

- §12：第 3 项拆为 3a（macOS，本文）与 3b（Linux、Windows）。
- §8：把“已知的剩余风险”改成 §6 的实测结论。
- §7：补上套接字位置与对端校验方式。
- `CLAUDE.md`：进度行与 `service` 参数的说明在阶段结束时更新。
