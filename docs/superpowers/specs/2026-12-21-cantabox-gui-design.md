# CantaBox GUI 设计

日期：2026-12-21　状态：待审批

标记说明：**[定]** 是用户明确说过的；**[提]** 是我补的提议，可以改；**[验]** 是还没证实的，除非另外注明，都在第一阶段验证。

## 1. 目的

用 Rust 做一个支持 mihomo 与 sing-box 双内核的桌面代理客户端，覆盖 Windows、Linux、macOS。**[定]**

起因 **[定]**：

- 现在用的 Clash Verge Rev 靠 WebView 渲染，占内存太大，有时还会在后台睡眠。
- 双内核是为了尽可能覆盖更多协议，比如用 Clash 内核时也能用 naive 节点。

2026-12-21 在开发机（M4 / 16 GB）上量到的参照：Clash Party 的界面进程 RSS 合计约 370 MB（共享内存有重复计算），mihomo 约 67 MB。大头是界面，不是内核。

"后台睡眠"的具体表现没有确认，按两种可能都处理：窗口久置卡住（窗口独立成进程），以及代理本身不响应（唤醒后检查内核，见 §6）。**[提]**

## 2. 目标与边界

**目标**

- 日常使用能替换掉 Clash Verge。
- 关窗后界面内存全部还给系统。初始目标 **[提]**：关窗后（不含内核）不超过 50 MB，开窗后界面进程不超过 150 MB。第一阶段实测后定死；达不到就回来重新讨论框架，不硬做。macOS 实测（2026-12-22，软件渲染）：关窗后托盘进程 14 MB，开窗后窗口进程 38 MB，均达标；Windows、Linux 待测，数字定死前阈值不变。口径：macOS 用活动监视器的“内存”（footprint），Windows 用专用工作集，Linux 用 PSS；“关窗后”是托盘与服务两个进程之和。
- 随包内核能接受的 Clash 订阅、sing-box 订阅都能直接导入。

**不做 [提]**

- 移动端。
- mihomo 与 sing-box 之间的规则、策略组互转。
- PAC。（DNS 覆写、定时备份、按订阅的规则/节点/策略组覆写原来也不做，2026-12-24 用户决定在第七阶段补上，见 `specs/2026-12-24-phase7-verge-parity-design.md`；覆写用文件，不做可视化编辑。）

**做成这样就算失败**

- 关窗后仍有大块界面内存常驻。
- 用户要自己弄懂"现在是哪个内核在跑"才能用。
- 选中 naive 节点时，有流量悄悄直连。

## 3. 界面与进程方案

| 方案 | 优点 | 代价 |
|---|---|---|
| A. GPUI + gpui-component | 虚拟列表、表格、图表、代码编辑器现成 | 1.0 之前，升级可能要改代码；小示例开窗约 88 MB |
| **B. Slint（选定）** | 1.17 起自带三平台托盘；有个人案例降到约 30 MB；GPL-3.0 可用 | 图表自己画；没有代码编辑器；功能多的页面写得慢 |
| C. WebView，关窗即销毁 | 能复用 CantaBox 的 Vue 界面 | 开窗时仍有 WebView 的开销，与起因相悖，排除 |

我推荐 A，用户选了 B，并说可以慢慢做。**[定]** 上面的内存数字都来自别人的小例子，第一阶段要自己量。

B 的短板这样补 **[提]**：

- 流量曲线用 Slint 的 `Path` 画。
- 应用内不做配置编辑器。最终配置只读查看；脚本用系统默认编辑器打开，保存后自动重新应用。

## 4. 订阅与内核

内核在添加订阅时选择，每个订阅记住自己的类型。**[定]**

| 类型 | 请求格式 | User-Agent **[提]** | 启动 |
|---|---|---|---|
| mihomo | Clash | `clash.meta/<内核版本>` | mihomo |
| sing-box | sing-box | `sing-box <内核版本>` | sing-box |
| CantaBox | 超集（§5） | `cantabox-gui/<版本>` | mihomo；有它不支持的节点时进入兼容模式（§6） |

- 前两种 UA 里不能出现 `cantabox`：面板按子串匹配 UA，否则会误发超集格式。
- 面板还没支持超集时，认不出的 UA 会拿到 Clash 格式（`internal/subscription/detect.go` 的 `defaultFormat`）。Clash 是合法的超集，所以客户端照常可用，只是没有 naive 节点。
- 每个订阅可以自定义 UA，应付挑客户端的机场。也可以导入本地文件，同样要选类型。
- 拉取时先直连，失败再经本地代理端口重试。没有 `Profile-Update-Interval` 时每 24 小时更新一次。
- 返回内容和所选类型对不上（例如选了 mihomo 却拿到 JSON 或 base64 链接列表）时，直接说明并建议换类型；mihomo 类型里出现 `naive` 时，建议改成 CantaBox 类型。
- 应用启动时用本地保存的上一份订阅，不等网络，开机静默启动时网络往往还没好。
- 读取 `Subscription-Userinfo`（用量、到期）、`Profile-Update-Interval`（自动更新间隔）、`Content-Disposition` 与 `Profile-Title`（名称）。

**处理流程**（每次更新、切换订阅、改设置都走同一条）：

```
拉取 → 解析 → 覆写 → 全局脚本 → 写入客户端设置 → 拆出中转节点 → 内核自检 → 启动/重载
                                                                     └ 失败：保留或换回上一份能用的配置，提示原因
```

- **覆写**（7c）：全局一份、每个订阅一份 YAML 文件，加规则、节点、策略组，改 DNS、hosts、TUN 参数，先全局后订阅，都在脚本之前。只认固定的九个键，作用范围同脚本；端口、TUN 开关、控制接口改不了。细节见 `specs/2026-12-24-phase7-verge-parity-design.md` §3.1。
- **全局脚本**：兼容 Verge 的 `main(config, profileName)`，用 QuickJS（`rquickjs`）运行，限制时长与内存（5 秒、64 MiB；细节见 `specs/2026-12-23-phase5a-script-design.md`）。只作用于 mihomo 与 CantaBox 订阅；sing-box 配置结构不同，套用 Clash 脚本会改坏。**[提]** 可以有几个，按顺序跑、合计 5 秒，在设置页的“规则”页签里管（`specs/2026-12-25-wantfix-design.md` §9）。
- **客户端设置**在脚本之后写入：端口、TUN、控制接口地址与随机密钥，脚本、覆写和订阅都改不了它们。日志级别也固定（mihomo `warning`、sing-box `warn`）：日志文件不轮转，`info` 每个连接记一行；日志页读控制接口，不受影响（两个内核都实测过）。`dns.listen` 一律去掉，不然订阅能在所有网卡上开一个 DNS 服务器。
- **provider 的存储路径**：`proxy-providers`、`rule-providers` 里只有 `type: file` 能写 `path`，会下载的由内核按网址哈希自己存。实测 `path: ./good.yaml` 会把远程内容写到可用配置上，`./candidate.yaml` 能在自检与重载之间换掉配置（2026-12-24）。
- **地理数据**：订阅里的 `geox-url`、`geo-auto-update`、`geo-update-interval` 一律去掉。内核会把下载内容写到所有订阅共用的 `GeoSite.dat` 等文件上，实测试用一个订阅后换回原订阅，`GEOSITE` 规则仍按它的内容走，原本拒绝的域名变成直连（2026-12-24）。
- **EasyTier 节点**：mihomo 的 `easytier` 是组网，对端能经它反向连进本机回环和局域网（实测），`proxies` 里有就拒绝整份订阅。provider 的正文客户端看不到，给每个 `proxy-providers` 并入 `exclude-type: easytier`；内核先筛类型、再执行 `override`，`override-expr` 能在筛过之后把类型改回来（实测），所以用了它的 provider 也拒绝。`tailscale`、`zerotier` 没有入向通道（看过 1.19.35 源码），照常放行（2026-12-24）。
- **sing-box 订阅**的 `inbounds` 整个换成客户端的（本地端口，加上开启时的 TUN；订阅自带 TUN 入站时沿用它的地址等参数），并写入 `experimental.clash_api`。订阅是不可信内容，顶层只取 `dns`、`ntp`、`certificate`、`http_clients`、`endpoints`、`outbounds`、`route`，另留不带 `path` 的 `cache_file`；`tor` 出站与 wireguard 以外的端点报错。wireguard 端点是双向的，对端发起的连接会按路由规则转进本机和局域网（实测），所以 `route.rules` 第一条固定是按端点 tag 拒绝入向，我们自己发出去的不受影响。sing-box 解析键名不区分大小写（实测 1.14.10），所以带大写或非 ASCII 字段名的订阅整份拒绝（`headers`、`predefined` 里的键除外）。`cache_id` 固定为订阅 id。
- **DNS 缺省值**：开 TUN 而 Clash 配置没有启用 `dns` 时，写入一份缺省的 fake-ip DNS，否则 TUN 下域名解析会出问题。配置自带 DNS 时不动它。
- **延迟缺省值**：mihomo 配置没写 `unified-delay` 时补 `true`（订阅写了按订阅），测速与自动测速组量的是已建连接上的一个往返。内核缺省关时建连和握手也算进去，同一节点的数值是 Clash Verge Rev 的两倍以上（2026-12-23 实测：模拟 100 ms 往返、http 测速地址，关约 204 ms，开约 102 ms）。sing-box 订阅不受影响。**[定]**
- **系统 DNS**（macOS）：开 TUN 时，服务把所有启用的网络服务的 DNS 换成 `223.5.5.5`，内核停掉时还原（期间被别人改过的不覆盖）；原值记在服务目录的 `dns.json`，服务启动时补还原。原因：系统 DNS 是路由器这类局域网地址时，查询按直连路由走物理网卡，`dns-hijack` 收不到，应用拿到污染结果（2026-12-23 实测：发给路由器的 `www.google.com` AAAA 返回 `2001::1`，发给公网 DNS 的返回假 IP）。代价：TUN 开着时解析不了路由器提供的局域网域名（`.local` 不受影响）；期间新增的网络服务不会换。Linux、Windows 没做，也没验证过是否需要。**[提]**
- **自检**：`mihomo -t` 或 `sing-box check`，兼容模式两份都检查。自检通过但启动后控制接口迟迟不响应，也算失败，换回上一份。
- **本机端口**：混合端口之外可以另开单独的 HTTP、SOCKS 端口（7b，缺省关），三个互不相同、都 ≥ 1024。起内核之前逐个查（mihomo 的混合、SOCKS 端口要 TCP 和 UDP，别的只要 TCP；对局域网开着时连 IPv6 一起查），用不了就报错、不启动。不能靠内核自己报：mihomo 绑不上只记一行日志、照常运行，看起来像启动成功，系统代理会指向占着端口的那个程序；sing-box 才会退出（2026-12-24）。
- **重载**：mihomo 走 `PUT /configs`；入口端口或局域网开关变了的除外，停旧起新（热重载时端口绑不上它照样回 204，两个端口对调还会互相挡住，2026-12-24 实测 1.19.35）。sing-box 1.14.10 的同名接口是空操作，只能重启进程（自检通过才停旧起新，内容没变不重启）。兼容模式下先启动新的 sing-box，再重载 mihomo，最后停掉旧的 sing-box，中间不会有指向空端口的节点。

## 5. 超集格式 v1（草案）

格式由用户定义 **[定]**，以下是供修改的草案 **[提]**。

原则：完整沿用 mihomo 的 YAML，只增加它没有的节点类型。策略组、规则、DNS 都不变，超集节点和普通节点一样按名字被策略组引用。

```yaml
cantabox: 1                  # 格式版本；缺省视为普通 Clash 配置

proxies:
  - name: 香港 naive
    type: naive              # 新增类型
    server: hk.example.com
    port: 443
    username: alice
    password: secret
    sni: hk.example.com      # 可选，缺省同 server
    quic: false              # 可选：不写 = TCP 走 HTTP/2、UDP 优先走 QUIC；true = 全走 QUIC（HTTP/3）；false = 全走 HTTP/2
    congestion-controller: cubic  # 可选，只对 QUIC 有效：bbr、bbr2、cubic、reno
    udp-over-tcp: true       # 可选，缺省 true，转发应用的 UDP；服务端要是 sing-box

  - name: 日本 snell
    type: snell              # mihomo 已有的类型，字段沿用它的
    server: jp.example.com
    port: 8443
    psk: shared-psk
    userkey: alice-key
    version: 4
```

- `quic` 与 `udp-over-tcp` 互不相关：前者决定怎么连服务器，后者决定能不能转发应用的 UDP。sing-box 的 naive 入站两样都支持；CantaBox 的 naive 入站带 TLS，已经在同一端口开了 QUIC，但防火墙要放行该端口的 UDP。
- naive 用 UDP over TCP 支持 UDP **[定]**，所以 `udp-over-tcp` 缺省开启（2026-12-24 改，原先缺省关）：naive 协议本身不转发 UDP，面板的订阅又不写这个字段，缺省关等于所有 naive 节点都没有 UDP。**实测**（macOS，不开 TUN，真实 sing-box 服务端）：订阅不写这个字段时 HTTP/2 与 QUIC 两种连法的 UDP 都通，写 `false` 时被拒。服务端不是 sing-box 时 UDP 仍然不通，应用要等到超时而不是立即被拒（按协议推断，没测过）；这种节点写 `udp-over-tcp: false`。
- `quic` 不写时，应用的 UDP 优先走 QUIC，不通再降级为 HTTP/2 上的 UDP over TCP **[定]**；TCP 固定走 HTTP/2，不受 UDP 被封、限速的影响（2026-12-24 改，原先缺省全走 HTTP/2）。sing-box 的 naive 没有原生的 UDP over QUIC（看过 1.14.10 源码，两端都只有 UoT 封装），所以“走 QUIC”是 UoT 封装跑在 QUIC 连接里：避开了 TCP，但同一个 UDP 会话内仍按顺序、丢包会重传。写 `true` 时全走 QUIC 且不会退回，UDP 被封锁的网络里会直接连不上。
- 证书一律校验，不提供跳过选项，与 CantaBox 现有做法一致。
- `cantabox` 大于客户端认识的版本时，提示升级客户端，不猜着解析。这个键在交给 mihomo 之前去掉。
- 新增类型只能写在 `proxies` 里。`proxy-providers` 由 mihomo 自己下载，客户端看不到里面的节点，v1 不支持在其中使用。新增类型也不支持 `dialer-proxy`，写了就报错，不悄悄忽略。
- 现有 Clash 客户端读不了这种格式：实测 mihomo 1.19.35 遇到一个 `type: naive` 就拒绝整份配置。所以面板必须把它作为单独的格式输出，不能混进现有 Clash 订阅。

转成 sing-box 出站时的字段对应：

| 超集字段 | sing-box 字段 |
|---|---|
| `server`、`port`、`username`、`password`、`psk`、`userkey` | 同名，`port` → `server_port` |
| naive `sni` | `tls.server_name`（`tls.enabled` 固定为 true） |
| naive `quic`、`congestion-controller` | `quic`、`quic_congestion_control`；没写 `quic` 时另加一个 QUIC 出站和 `urltest` 组，只给 UDP 用（§6） |
| naive `udp-over-tcp` | `udp_over_tcp`（没写按 true，写 `false` 才不加） |
| snell `version` 4 或 5 | `version: 4` |
| snell `obfs-opts.mode`、`obfs-opts.host` | `obfs_mode`、`obfs_host` |

## 6. 兼容模式

**哪些节点交给 sing-box**，一张表决定，加协议就加一行：

| 节点 | 处理 | 依据 |
|---|---|---|
| `naive` | sing-box | mihomo 1.19.35 报 `unsupport proxy type: naive` |
| `snell` 带 `userkey`，版本 4 或 5 | sing-box（都写成出站版本 4） | mihomo 报 `userkey is only supported on version 6`；版本 5 的映射与面板现有代码一致 |
| `snell` 版本 6 带 `userkey` | mihomo | 配置检查通过，实际连接已验证（2026-12-22，真实 v6 服务器经 mihomo 1.19.35 连通） |
| 其他 | mihomo | 自检失败就按原文报错，不自动转交 |

**工作方式**：表里命中任意一个节点，就同时启动两个内核。**[定]** mihomo 始终是主内核，负责分流、TUN 和 DNS；sing-box 只做本地中转。

```
应用 → mihomo（规则 / 策略组 / TUN）
         ├─ 普通节点 ───────────────→ 服务器
         └─ 中转节点（socks5，用户名 n3）
               → 127.0.0.1:随机端口 → sing-box（按用户名选出站）→ naive 服务器
```

- 每个中转节点在 mihomo 配置里换成同名的 socks5 节点，策略组和规则不用改。
- sing-box 只开一个本地端口，每个节点一个用户名，用 `auth_user` 规则对应到出站，没命中的一律拒绝。端口与密码每次启动随机生成，本机其他程序用不了。
- naive 没写 `quic` 时，同一个用户名有两条路由规则：UDP 到 `urltest` 组（成员依次为 QUIC、HTTP/2 出站），其余到 HTTP/2 出站；`udp-over-tcp: false` 时没有 UDP，也就不加。**实测**（2026-12-24，macOS，sing-box 1.14.10，真实服务器，本地转发器丢弃 UDP 模拟封锁）：启动时就被封，6 秒后 UDP 降级成功；中途被封，31～61 秒后降级，期间 UDP 不通、TCP 一直正常；恢复后 28～30 秒换回 QUIC。`urltest` 按延迟选（容差 50 毫秒），不是严格的优先级：QUIC 比 HTTP/2 慢 50 毫秒以上时会用 HTTP/2；降级之后要等 HTTP/2 慢出 50 毫秒才换回来，两者一样快的线路会停在 HTTP/2。代价：10 个节点时 sing-box 内存从 20 MB 到 36 MB；有 UDP 流量的节点每 30 秒测一次速，没有流量 1 分钟后停。
- 界面上只显示"兼容模式"标记和原因。连接页只列 mihomo 的连接，避免重复；日志页合并两边并标明来源。
- sing-box 退出时按退避重启；期间中转节点不可用，自动测速组会选别的节点。

**必须验证的三点 [验]**

1. **回环**：mihomo 开着 TUN 时，sing-box 发往服务器的流量不能又被 TUN 抓回来。主要手段是 sing-box 的 `auto_detect_interface`（出站绑定物理网卡）。另在 mihomo 规则最前面加 `PROCESS-NAME,sing-box,DIRECT` 兜底，但全局模式不看规则，不能只靠它。**已验证**（2026-12-22，macOS）：规则模式与全局模式下，只靠 `auto_detect_interface` 就没有回环（测的是 HTTP/2）。QUIC 走 UDP 套接字，另外看过（2026-12-24，macOS，TUN 开着）：同样绑在物理网卡上，去掉 `auto_detect_interface` 才会进 TUN；没有在 TUN 下跑完整的应用流程。
2. **UDP**：naive 协议本身不转发 UDP，靠 `udp-over-tcp`（缺省开，§5）。**实测**（2026-12-22，macOS）：mihomo 规则模式下，`udp: false` 的节点会被 UDP 流量跳过、落到 DIRECT，真实 IP 泄漏，所以不能用 `udp: false`。改为中转节点一律写 `udp: true`，让 UDP 一律交给 sing-box：关掉 `udp-over-tcp` 的 naive 出站会拒绝它（失败而非直连），开了的可以转发（已验证能通且不直连）。新设计在规则与全局两种模式下均已验证：UDP 失败而不直连，开了 `udp-over-tcp` 的能通。
3. **域名解析**：开 TUN 且用 fake-ip 时（CantaBox 的 Clash 订阅就是），sing-box 如果用系统 DNS 解析服务器域名，会拿到 mihomo 的假地址，再绑到物理网卡就连不上。所以中转配置要显式指定 DNS 服务器（取配置里 `proxy-server-nameserver`、`default-nameserver` 中第一个 IP 形式的，都没有就用 `223.5.5.5`），并设为 `route.default_domain_resolver`，查询同样走物理网卡。**实测**（2026-12-22，macOS）：naive 出站在没有显式 DNS 时也连得上（它内置的网络栈自己解析），所以这条对 naive 没有复现；对由 sing-box 解析域名的出站（如 snell）未测，保留显式 DNS。

**内核看护**：定时器发现时间跳变（说明系统刚唤醒）或进程退出时，检查控制接口是否响应，不响应就重启内核。

## 7. 进程结构

一个可执行文件，三种运行方式 **[提]**：

| 进程 | 权限 | 生命周期 | 负责 |
|---|---|---|---|
| 托盘（默认） | 用户 | 常驻，单实例 | 托盘菜单、设置与订阅、处理流程、系统代理、热键、内核看护 |
| 窗口（`ui`） | 用户 | 开窗启动，关窗退出 | 全部页面 |
| 服务（`service`） | root / SYSTEM | 首次开 TUN 时安装 | 只负责启动、重载、停止内核和报告状态，macOS 上随内核改、还原系统 DNS（§4） |

- 窗口通过本地套接字向托盘发命令；流量、连接、日志直接读内核的 Clash API。窗口崩溃不影响代理。
- 套接字只有当前用户能访问，内核密钥只通过它传给窗口，不放在命令行参数里（其他用户能看到）。
- 托盘与服务之间同理：macOS 上是 `/var/run/cantabox-gui.sock`（0600，属主为安装者），服务在读任何字节之前先检查对端 euid 等于安装者；服务目录 `/Library/Application Support/CantaBox/`（`bin` 755，内核家目录 700，均为 root）。详见 `specs/2026-12-22-phase3a-tun-service-design.md`。
- Linux（3b，未在真机验证）：同一套 Unix 套接字，路径 `/run/cantabox-gui.sock`，服务目录 `/opt/cantabox/`，systemd 单元常驻，`pkexec` 提权安装。Windows（3b，未在真机验证）：SCM 服务 `CantaBoxTun`，命名管道 `\\.\pipe\cantabox-gui.service`，DACL 只放行 SYSTEM 与安装者，内核放进 Job Object 随服务而灭，服务目录 `%ProgramFiles%\CantaBox\`，UAC 提权安装。详见 `specs/2026-12-23-phase3b-linux-windows-service-design.md`。
- 应用升级（或降级）后，服务里还是装它时那份程序和内核（6c）：版本号不同算过期，协议号相同照常起内核，设置页给“更新服务”按钮，由用户授权重装。
- 不开 TUN 时由托盘直接以用户权限运行内核，不需要安装服务。两条路共用同一个内核运行模块。
- 托盘正常退出时停掉内核并恢复系统代理。托盘崩溃时内核继续跑，重启后接管：开着 TUN 的向服务查询，没开的按进程号文件找回（要核对可执行文件路径，防止误杀别的进程）。
- 设置用一个文件，订阅各一个文件，不用数据库。选中的节点由托盘按订阅记录，内核启动后再写回去：mihomo 的缓存只按策略组名区分，两个订阅都有 `PROXY` 组时会互相覆盖。所以切换节点要经过托盘，窗口不直接调内核切换；测速和断开连接可以直接调。
- 单个 crate，按模块划分，不拆 workspace。

## 8. 安全

订阅是外来内容，开 TUN 时会以 root 运行，所以：

- 服务只接受安装它的那个用户：Unix 套接字检查对端 UID，Windows 命名管道用 ACL 限制。
- 服务只运行自己目录里的内核，目录仅管理员可写；配置以内容传入，写进服务自己的目录。
- 服务端再次强制覆盖会写文件或对外监听的字段（日志输出路径、缓存路径、外部界面目录、控制接口地址等），不信任调用方已经处理过。sing-box 配置要按 §4 的同一套规则复查（含字段名大小写）。
- **局域网访问**（7b）：缺省关，用户在设置里打开才对局域网监听，没有密码。服务只认 mihomo 的布尔值 `allow-lan: true` 和 sing-box 入站恰好写成 `listen: "0.0.0.0"`，别的写法都按只听本机处理；`bind-address`、`listeners` 由服务按自己查到的局域网地址写，`lan-allowed-ips`、`lan-disallowed-ips`、`skip-auth-prefixes` 一律删掉。入口端口至多三个（混合、HTTP、SOCKS），都要 ≥ 1024。mihomo 听通配地址时连 IPv6 一起听，`bind-address` 写 `0.0.0.0` 也一样，而家用宽带的 IPv6 多半是公网地址；`lan-allowed-ips` 又只管 TCP、不管 SOCKS 的 UDP（2026-12-24 实测 1.19.35）。所以不听通配地址，端口自己只听本机，再按局域网 IPv4 地址逐个加监听，换了网络由托盘热重载跟上。订阅和备份都打不开局域网访问。
- 控制接口只监听 127.0.0.1，密钥每次启动随机。开 TUN 时重载也交给服务做，配置同样先过上一条的检查。
- 控制接口过滤代理（4c）：3a 实测 mihomo 1.19.35 的 `PUT /configs` 能用 `payload` 塞进整份新配置、绕过上面的检查（额外监听任意地址、让 `ntp.write-to-system` 生效）。所以服务让内核在自己挑的端口上用自己生成的密钥听，托盘给的端口上是服务的代理，只认托盘给的密钥，只放行：`GET` `/version` `/configs` `/proxies` `/rules` `/providers/rules` `/connections` `/traffic` `/logs` `/group/{组}/delay`，7a 起加 `/proxies/{名}/delay` `/providers/proxies` `/providers/proxies/{集}/{名}/healthcheck`，7d 起加 `/memory`（只读，首页的内核内存）；`PUT /proxies/{组}`（体只有 `name`）；7a 起加 `PUT /providers/{proxies,rules}/{名}`（让内核重新下载，不许带体）；`DELETE /connections/{id}`；`PATCH /configs`（体只有 `mode`，值是 `rule`、`global`、`direct`）。其余一律 403。实现与解析限制见 `specs/2026-12-23-phase4c-settings-subs-design.md` §2 和 `src/guard.rs`。2026-12-23 用户在本机开 TUN 确认可用（macOS）。
- 开 TUN 期间内核被杀或服务重启时没有 kill switch：实测 sing-box 被 `kill -9` 后约 4 秒、服务被 `kill -9` 后至少 8 秒才恢复，期间流量回落到原来的路径。
- 订阅地址等同密码：文件权限 0600，日志与报错里只显示域名。窗口平时也只拿到域名，编辑页点了小眼睛才取完整的，收起、离开就清掉（`specs/2026-12-25-wantfix-design.md` §3）。
- **`clash://` 链接**（7c；`cantabox://` 规则相同）来自任意网页：只认 `install-config`，订阅地址只收 `http`、`https`，限长；名称去掉控制字符和改变书写方向的字符。用户在窗口里点“添加”之前不联网，只留最后一个。安装时只声明能处理，不抢默认。
- 内核更新只从官方 GitHub Release 下载，校验摘要后再替换；新内核起不来就换回旧的。装了服务的，替换服务目录里的内核要再次请求管理员授权，不让服务自己接收可执行文件。
- 应用升级（7e）同样只从官方 GitHub Release 下，文件地址由应用自己拼，没有摘要、对不上、版本不更大都不装。信任的是 GitHub 的 TLS 和摘要；安装包是临时签名，验签只能说明没有损坏。要提权安装的，提权之后先复制到只有管理员能写的目录再核对一次。
- WebDAV 备份（7e）只收 https，密码明文存在只有本人能读的 `webdav.json`，不进设置、备份、日志，也不发给窗口；重定向到别处时不带密码。
- 设置里可以卸载服务；卸载应用时一并移除服务和它的目录。

## 9. 第一版功能

页面：首页（流量曲线、当前节点、模式、开关）、代理（分组、测速、切换）、订阅、连接（筛选、断开）、规则、日志、测试（网站延迟与十二项解锁检测，后六项是 7f 加的）、设置。首页另有出口 IP、内核内存、连接数（7d）。

系统功能：TUN、系统代理（从菜单退出、注销、关机、被 SIGTERM 时关掉；被强杀的下次启动时恢复；只关还指着我们设的地址和端口的，别的代理软件后来改过的不动；7b 起开着时每 10 秒看一次，换了网络自动补设，另有缺省关的“锁定系统代理”，1 分钟内重设 3 次仍被改就停手；可加绕过名单；Linux 支持 GNOME 与 KDE）、局域网访问与单独的 HTTP/SOCKS 端口（7b，见 §4、§8）、开机启动、静默启动、全局热键、全局脚本、覆写文件、从连接页加规则、`clash://` 与 `cantabox://` 导入（7c）、单独停用一条规则、托盘切换订阅、节点与模式，断开全部连接、复制代理环境变量、显示网速（7d）、内核更新、应用更新检查（缺省只在用户点时查；7e 起可以打开每天自动查）、应用内升级（7e，用户确认后下载、校验、替换并重新打开，新版起不来换回旧的；换不了的装法仍打开下载页）、备份与恢复（手动；7e 起可以定时存在本地并传到 WebDAV）、Windows 上放行应用商店程序访问本机代理（7f，手动点，能撤销）。

- 规则/全局/直连切换：sing-box 订阅只有在配置里写了 `clash_mode` 规则时才显示，否则切了也没效果。
- 外观沿用 CantaBox：默认暗色，可切亮色或跟随系统（7f），中英双语。界面稿在第四阶段开始前确认过。

## 10. 分发 [提]

- 平台：macOS、Windows、Linux，各 x64 与 arm64。安装包：dmg、exe、deb 与 AppImage。
- 两个内核随包附带固定版本，装完离线可用。Windows 与 Linux 的 sing-box 要连同 `libcronet` 一起放在同一目录，否则 naive 不可用。
- mihomo 的 GEOIP、GEOSITE 规则要用地理数据文件，也随包附带（Clash Verge 和 Clash Party 都这样做）。否则首次启动要从 GitHub 下载，而这时代理还没起来。地理数据随应用升级更新；6a 定过应用内不单独下载，2026-12-24 改为第七阶段 7e 加手动更新 **[定]**（已做，见第七阶段设计 §5.6）。
- 许可证 GPL-3.0，与 CantaBox、两个内核以及 Slint 的 GPL 选项一致。
- Linux 托盘依赖 StatusNotifierItem，GNOME 要装扩展。没有托盘时，再次启动应用即打开窗口。
- 第六阶段决定公开发到 GitHub、暂不签名公证（2026-12-23 **[定]**）：macOS 与 Windows 首次打开会提示未知开发者。

## 11. 测试

- 转换逻辑用样例文件测：超集配置 → mihomo 配置 + sing-box 配置，覆盖 §6 表里的每一行。
- CI 用真实内核自检生成的配置，三个平台都跑。
- 中转链路端到端：命中的用户名能通，未知用户名和无密码被拒。
- 服务拒绝其他用户的连接，并覆盖 §8 列出的危险字段。
- 脚本死循环和超内存能被终止。
- 新配置启动失败时换回上一份；两个订阅有同名策略组时，选中的节点互不影响。

## 12. 阶段

每个阶段单独写计划，做完能用再进下一个。

1. **验证与骨架**：托盘加窗口双进程；三平台实测内存；中文显示与输入法；用真实 naive 服务器验证 §6 的三点和 Snell v6（TUN 用管理员权限手动启动内核，不等服务）；macOS 下托盘进程不占 Dock、窗口进程正常显示。
2. **内核与订阅**：三种订阅、处理流程、兼容模式、系统代理，加一个最简单的订阅页和托盘菜单。做完就能不开 TUN 日常使用。拆成 2a（mihomo 订阅、处理流程、内核看护、系统代理；已在 macOS 完成，见 `docs/superpowers/phase2/report.md`）与 2b。2b 再拆成 2b-A（CantaBox 订阅类型与兼容模式；已在 macOS 完成，见 `docs/superpowers/phase2/report-2b-a.md`）和 2b-B（sing-box 作为主内核的订阅类型；已在 macOS 完成，见 `docs/superpowers/phase2/report-2b-b.md`）。
3. **TUN 服务**：三平台的安装、卸载、授权与 §8 的检查。拆成 3a（macOS：LaunchDaemon + Unix 套接字 + osascript 授权；已在 macOS 完成，见 `docs/superpowers/phase3/report-3a.md`）与 3b（Linux：systemd + pkexec；Windows：SCM + 命名管道 ACL + UAC；代码已写完，但只在 macOS 上编译验证，真机验证见 `docs/superpowers/phase3/report-3b.md`）。
4. **主要界面**：首页、代理、订阅、连接、规则、日志、设置。拆成 4a（外壳与暗色主题、首页、代理、订阅，见 `specs/2026-12-23-phase4a-main-window-design.md`）、4b（连接、日志、规则）、4c（设置页、订阅页补全、亮色主题、英文、§8 控制接口过滤代理；已在 macOS 完成，见 `docs/superpowers/phase4/report-4c.md`）。
5. **补齐功能**：拆成 5a（全局脚本，见 `specs/2026-12-23-phase5a-script-design.md`）、5b（开机启动、静默启动、托盘切节点、热键，见 `specs/2026-12-23-phase5b-startup-tray-hotkey-design.md`）、5c（内核更新、备份恢复，见 `specs/2026-12-23-phase5c-update-backup-design.md`；已在 macOS 完成，见 `docs/superpowers/phase5/report-5c.md`）、5d（测试页，见 `specs/2026-12-23-phase5d-test-page-design.md`；已在 macOS 完成，见 `docs/superpowers/phase5/report-5d.md`）。
6. **打包发布**：三平台安装包、签名、更新检查。拆成 6a（macOS 安装包，见 `specs/2026-12-23-phase6a-macos-package-design.md`；已完成，见 `docs/superpowers/phase6/report-6a.md`）、6b（GitHub 仓库与 Actions，Windows、Linux 包，见 `specs/2026-12-24-phase6b-ci-packages-design.md`；已完成，见 `docs/superpowers/phase6/report-6b.md`）、6c（应用内检查更新，以及应用升级后更换 TUN 服务里的旧副本，见 `specs/2026-12-24-phase6c-update-design.md`；已完成，见 `docs/superpowers/phase6/report-6c.md`）。

7. **补齐与 Clash Verge Rev 的差距**：7a 代理与更新、7b 网络、7c 订阅与规则、7d 托盘与首页、7e 备份与更新、7f 收尾。见 `specs/2026-12-24-phase7-verge-parity-design.md`；都已在 macOS 的隔离环境里完成，报告在 `docs/superpowers/phase7/`。要动真机的检查还没做，照 `docs/superpowers/phase7/machine-checklist.md` 过一遍之后才算完。

另一个独立项目：在 `cantabox` 仓库里输出超集格式，格式定稿后在那边单独设计。在此之前用手写的本地文件测试兼容模式。

## 13. 留给实现者

模块划分、本地套接字的消息格式、系统代理/热键/开机启动用哪个 crate、退避时长、脚本的具体时长与内存上限、Snell v6 在 mihomo 里的其余字段名（按当时的官方文档核对）。
