# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目

用 Rust + Slint 写的桌面代理客户端，双内核（mihomo 为主；sing-box 跑 sing-box 订阅，并给 naive/snell 等 mihomo 不支持的节点做本地中转），目标平台 Windows / Linux / macOS，GPL-3.0。起因是 Clash Verge 的 WebView 占内存大，所以**关窗后内存必须全部还给系统**是第一约束。

开发过程中的设计文档、实施计划、实测报告和真机清单已于 2026-12-26 从仓库删除，需要时从 git 历史取：`git show baa43c6:docs/superpowers/<路径>`（列目录用 `git ls-tree -r --name-only baa43c6 docs/superpowers`）。代码注释里的“设计 §x”指其中的 `specs/2026-12-21-cantabox-gui-design.md`，“phase1 报告”“3a 报告”等指 `phase<N>/report*.md`。CantaBox 订阅格式见 `docs/subscription-format.md`。

当前进度：第一到第七阶段都已完成，已发布到 1.0.0。验证情况：

- macOS 真机上还没做的：从真的 0.2.0 发布做应用内升级；0.2.1、0.2.2 两轮整改的检查（系统通知、下载取消、托盘两行网速、规则启停、多个全局脚本、`cantabox://` 等）。
- `service::PROTO` 是 10（`harden` 放行给节点集打开 UDP 的那一句 `config::FORCE_UDP`；1.0.0 带的是 10，0.4.0 是 8，0.3.0 是 7）、备份格式是 4（订阅带自己的脚本）。
- 改了升级、安装包或提权脚本，要在分支上手动跑一次 `release.yml`（它们的冒烟脚本只在那里跑，不打标签不会发布）。

下一步：做上面那次真的升级。

## 命令

```sh
cargo build --release                 # release 配置：opt-level=s, LTO, strip, panic=abort（内存指标以此为准）
cargo run -- ui                       # 直接起窗口进程；无参数或 `clash://…` = 托盘进程；其他参数报错退出码 2（`service --owner-uid <uid>` 只能由安装的服务调用，非 root 会拒绝；`finish-upgrade` 只由应用内升级自己起，任务从标准输入来）
scripts/dev-ui.sh                     # 隔离 HOME + 假订阅起托盘和窗口看界面（端口 17890），关窗即结束；DEV_EMPTY=1 看空状态。带 CANTABOX_DEV=1：系统代理、TUN 开关不碰本机。自己起托盘时也必须带它并隔离 HOME，否则会停掉正在用的那个 CantaBox 的内核
cargo test                            # 全部单测（tray 测试会起 /bin/sleep 和 kill，仅 Unix）。测试要端口用 `kernel::free_port`，别自己绑 0 号端口再放开：同时在起子进程的话，刚放开的端口还在它手里
cargo test store::tests::lock_is_exclusive_and_released_on_drop   # 单个测试
cargo clippy --all-targets && cargo fmt
scripts/check-cross.sh                # 对 Linux、Windows 目标做 cargo check（含测试代码），改了平台相关代码必跑；CROSS_CMD=clippy 换成 clippy
sudo python3 scripts/test-gateway.py --kernels <内核目录>      # 只能在 Linux 上跑：网络命名空间里验旁路由（系统开关由脚本设）
sudo python3 scripts/test-gateway.py --service <程序> --kernels <内核目录>   # 同上，但起真正的 TUN 服务（CI 的 Linux 那台跑）；会用 /opt/cantabox，装着 CantaBox 的机器上拒绝运行

scripts/measure-run-macos.sh [winit-femtovg|winit-software]      # 托盘/开窗/关窗三个内存点，需终端有辅助功能权限
CANTABOX_MIHOMO=/path/to/mihomo cargo run   # 内核位置：该环境变量 → <数据目录>/bin（应用内更新放这里）与可执行文件同目录里版本高的那个；开发时可指向 spikes/relay/bin/mihomo
scripts/package-macos.sh [arm64|x64]  # macOS 安装包到 dist/（内核版本在 packaging/kernels.lock；图标改 assets/icon.svg；托盘三种状态 Windows、Linux 是彩色的 assets/tray-{off,proxy,tun}.svg，macOS 是单色的 assets/tray-mac-{off,proxy,tun}.svg，两套同形状、要一起改；MCP 操作完亮 3 秒的机器人是另一对 tray-robot.svg、tray-mac-robot.svg；再跑 swift packaging/icon.swift 出各个 PNG 与 ico）
scripts/package-linux.sh [x64|arm64]  # deb 与 AppImage，只能在 Linux 上跑；package-windows.sh 同理（Git Bash + NSIS，出安装程序和绿色版 zip）。smoke-* 会装卸软件并真的升级一次，只在 CI 上跑（release.yml，推分支不触发，可手动运行）
# CI：推送即在三平台跑测试（.github/workflows/ci.yml）；依赖漏洞每周扫一次，Cargo.lock 变了也扫（audit.yml）；推 v<版本> 标签出全部安装包并建草稿发布（release.yml）
# 打标签前先改 Cargo.toml 的版本号：应用检查更新和“TUN 服务过期”都靠比版本号
scripts/measure.sh <pid>              # macOS footprint / Linux PSS，输出 MB；Windows 用 measure.ps1 -ProcId <pid>
```

兼容模式验证脚本在 `spikes/relay/`（`./run.py <case>`，TUN 类要 `sudo` 且先退出 Clash Verge）。需要自己准备 `local.env` 和 `bin/{mihomo,sing-box}`，都不入库；这是一次性验证，不是应用代码。

## 架构（需要跨文件才能看懂的部分）

**一个可执行文件，按参数分四种运行方式**：

| 参数 | 进程 | 说明 |
|---|---|---|
| 无，或 `clash://…` | 托盘 | 常驻、单实例（`tray.lock` 文件锁，进程被杀自动释放，不能改成“文件存在”判断）；以后承载设置、订阅处理流程、内核看护 |
| `ui` | 窗口 | 由托盘 `WindowHandle` 拉起，关窗 = 事件循环退出 = 进程退出，内存才会还给系统 |
| `service --owner-uid <uid>`（macOS、Linux）/ `--owner-sid <sid>`（Windows） | root/SYSTEM | TUN 用，只负责启动/重载/停止内核（macOS 上还随内核改/还原系统 DNS，Linux 作旁路由时还管系统转发开关和阻断规则）；由 LaunchDaemon / systemd / SCM 拉起，非 root 直接退出，不要手动运行 |
| `finish-upgrade` | 收尾进程 | 应用内升级时由托盘用旧版程序拉起：等托盘退出、打开新版、等它报到，等不到就换回旧的 |

- 平台专有代码在 `src/platform/`：`mod.rs` 是门面（调用处只写 `platform::…`、不写 `cfg`），背后是 `macos.rs`、`linux.rs`、`windows.rs`；三者生成脚本/unit/plist/SDDL 的纯函数在所有平台都编译并带单测，只有真正调系统的几行用 `cfg`。托盘的退出清理在 `platform::on_exit`（Unix：`atexit` + 信号；Windows：隐藏窗口接会话结束消息），注销、关机不会走菜单里的退出。TUN 服务的安装者在 `service::Opts.owner` 里是字符串（Unix 的 uid / Windows 的 SID）；Unix 上校验靠套接字权限 + `SO_PEERCRED`/`LOCAL_PEERCRED`，Windows 上靠管道 DACL。
- 热键（5b，`hotkey.rs`）：组合键解析与录入是纯函数；注册在托盘的 UI 线程（`Registrar`，事件循环起来后建）；窗口录入认物理键位（winit 事件钩子），不能用 Slint 的字符。开机启动项的生成函数在三个平台模块里，窗口进程直接调 `platform::set_autostart`，不经托盘。Windows 上是登录时触发的计划任务 `CantaBox-<SID>`（`Run` 项会被系统排到很晚才起），建不成退回 `Run` 项；老版本开着的 `Run` 项由托盘启动时换过来（`platform::migrate_autostart`，开发实例、绿色版不换，任务管理器里停用了的不换）。卸载程序按 `CantaBox-*` 删任务。
- Windows 绿色版（`portable`）：程序旁边有 `portable.txt` 就是，只有 zip 里带；数据在旁边的 `data\`，`store::data_dir` 先看它。开机启动、关联链接、开 TUN 要装服务时，先经 `portable::ask`（窗口）或 `confirm`（托盘、热键）弹系统对话框，确定了才做；安装版直接放行。它和安装版的数据目录不同，`tray.lock` 互相管不到，所以 Windows 上托盘另外占一个名字（`platform::only_tray`）：两个托盘同时跑，后起的会停掉前一个在 TUN 服务里的内核。
- 目录：到处要用的模块在 `src/` 下有自己的名字，只有它（和少数几处）用的放进它的目录：`config/`（`relay`、`overlay`、`script`、`mask`，覆写文件的模板）、`kernel/`（`api`、`process`、`groups`、`follow`）、`service/`（`server` 是服务那一头，`guard`、`harden`、`sysdns`、`gateway` 给它用（网卡清单 `gateway::others_in` 引擎也用）；协议和托盘这一头在 `mod.rs`）、`platform/`（三个平台、`sysproxy`）、`update/`（`upgrade`、`geo`）、`backup/`（`webdav`）、`engine/`（`chores`，和引擎自己拆开的各块，见下一条）、`tray/`（`meter`、`text`、`window`）、`ui/`（`probe` 也在这里）、`mcp/`（`mod.rs` 是权限、设置、开关和每次调用的记录，`http` 是 HTTP 一层，`rpc` 是两代 MCP 协议，`tools` 是工具表，`log` 是操作日志）。下面只写模块名。挪了带冒烟测试的模块（`update::upgrade`、`platform::windows`），`scripts/smoke-*` 里写死的测试路径要一起改：`--exact` 对不上名字时跑 0 个也算成功。
- 引擎（`src/engine/`）仍是一个 `Engine`、一把引擎锁，只是按事情分文件各写一段 `impl Engine`：`mod.rs`（`Engine`、`Inner`、取锁和各处公用的小方法）、`host`（系统代理和 TUN 服务两条改整台机器的路，可换成假的）、`run`（起、停、接管、看护内核，换回上一份可用配置）、`apply`（`try_apply` 一路）、`custom`（覆写与全局脚本）、`rules`、`subs`（含待确认的导入链接）、`nodes`、`net`（端口、局域网、系统代理）、`tun`、`updates`、`backups`、`prefs`、`status`、`gateway`（旁路由的开关、看护和换内核时的交接）。“存设置 → 应用 → 失败改回”必须在同一把锁里，别把锁或 `Inner` 按文件拆开。私有的只在自己文件里用，跨文件用的是 `pub(super)`；对外的类型由 `mod.rs` 导出，外面只写 `crate::engine::…`。单测跟着各自的文件，共用的测试件在 `testing.rs`；只有 Unix 的测试才用到的导入要加 `#[cfg(unix)]`，不然 Windows 上 clippy 报没用到。
- 模块分工（2a）：`store`（数据目录、设置、订阅文件、`run.json`）、`subscription`（拉取与内容判断；地址检查 `check_url` 窗口和引擎共用；`hide_urls` 把一段话里的网址只留域名，会出现在锁屏、菜单、日志里的文字都要过它）、`config`（订阅 + 设置 → mihomo 配置，纯函数）、`links`（节点链接和链接列表 → Clash 配置，纯函数；naive 和 snell v4–v6 交给 sing-box，字段对照 mihomo 的 `common/convert`；链接就是口令，报错和日志都不带它）、`script`（QuickJS 按顺序跑几个全局脚本，合计最多 5 秒，纯函数；清单在 `Settings.scripts`，内容在 `scripts/<编号>.js`，编号 `script` 是老的 `script.js`，它的开关要照旧写回 `Settings.script`，升级失败退回旧版靠它；每个订阅另有自己的一个 `subs/<编号>.script.js`，排在全局脚本之后、和它们合计 5 秒，sing-box 订阅不过脚本；引擎在 `config::build*` 之前经 `config::customize` 依次并全局覆写、订阅覆写、跑脚本，托盘每 2 秒经 `Engine::poll_custom` 看这些改没改，应用过就让 `Status.applied` 加一，窗口靠它重读规则；看护内核的 `tick` 和要联网的 `update_due`、`auto_test` 在两个线程里，后者再慢也不耽误看护；后台出事发系统通知只经 `Engine::alert`（托盘用 `take_alerts` 取走发出去），用户在界面上点的操作不走它；新写的停内核路径，没从 `g.kernel` 里拿走的话要持 `toggle_guard` 或走 `stop_kernels`，否则看护会当成崩溃）、`config` 里的流量隧道（`Settings.tunnels`，规则在 `store::check_tunnels`：只听 127.0.0.1、端口不低于 1024、和入口端口不重；在脚本之后写入，订阅、覆写里自带的 `tunnels` 照样删掉；出口不在当前配置里的整条不写——内核见了不认识的名字整份自检失败，去掉出口名又会照规则走、可能直连；隧道端口也在 `config::entries` 里，增删要停旧起新；`service::harden` 只认 `config::tunnel_value` 那种写法）、`config::without`（在脚本之后去掉停用的规则；兜底的 `MATCH` 和我们插的 sing-box 直连不许停用，`Engine::set_rule` 和这里两处都挡，少了兜底的流量会直连）、`overlay`（覆写文件的解析、合并，以及“加规则”按文本插一行，纯函数；改的是用户手写的文件，不能解析后重新序列化）、`deeplink`（解析 `clash://`、`sing-box://`、`singbox://`、`cantabox://` 链接，纯函数；认哪些、各自先选好哪种订阅类型看 `SCHEMES`，加一种还要改 `Info.plist`、`.desktop`、`installer.nsi`；内容来自任意网页，报错和日志里不许带链接）、`kernel`（自检和端口在 `mod.rs`，进程在 `process`，Clash API 在 `api`，外面只写 `crate::kernel::…`；要节点信息用 `Api::nodes`，`/proxies` 里没有节点集里的节点；起内核前按 `config::entries` 逐个查入口端口，因为 mihomo 绑不上不报错；进程一起来就经回调落盘到 `run.json`，免得等应答时托盘没了留下孤儿）、`engine`（托盘进程的核心，所有改配置的操作走 `Engine::try_apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为可用配置；mihomo 订阅走热重载，入口端口或局域网开关变了（`same_entries`）和 sing-box 订阅只能停旧起新）、`ipc`（窗口 → 托盘套接字，每条请求带令牌；待确认的链接完整地址只在托盘里，窗口只拿到编号、域名、名称；存着的订阅地址只有在编辑页点了小眼睛才经 `SubUrl` 给窗口，收起、切页、保存后要清掉）、`sysproxy`（设置与读现状；系统里原有的 PAC 优先于我们设的代理，打开时先记进 `pac.json` 再关掉，关闭时放回；引擎只经 `engine::host` 给的 `ProxyCtl` 用它，开发实例里是空操作；`Watch` 判断要不要设回去，托盘在第三个线程里每 10 秒经 `Engine::watch_proxy` 看一次；同一个线程经 `Engine::watch_lan` 看局域网地址变没变：mihomo 对局域网是按地址逐个监听的，不能听通配地址，`lan-allowed-ips` 不管 UDP）、`sysdns`（TUN 开着时的系统 DNS，只由服务调用）、`service::gateway`（Linux 旁路由：记下并设系统转发开关、加策略路由 9120 与 9121 挡住没进 TUN 的转发流量、停用时还原；内核用 `auto-redirect` 接管，只管选定的网卡，别的列进排除清单）、`guard`（TUN 服务里的控制接口过滤代理，内核接口新增用法要同时加放行清单并让 `service::PROTO` 加一）、`mask`（最终配置发给窗口前遮盖密码；MCP 关了脱敏时 `Engine::config_text(false)` 走 `mask::control`，口令照给，控制接口和它的密钥还是去掉）、`update`（查 GitHub、下载校验、换内核文件与换回，编排在 `Engine::update_kernel`；`Watch` 管进度与取消，取消不算失败）、`upgrade`（应用内升级：按装法挑安装包、换上、收尾与退回；能做完的都在托盘退出之前做完，换不了的装法只给发布页；信任的是 GitHub 的 TLS 和摘要，不是签名）、`geo`（地理数据更新；mihomo 热重载不重读这些文件，换完要重启内核，装了服务的两边一起换）、`chores`（定时备份、自动检查上次做到哪了，落在 `chores.json`；托盘在第四个线程里每 10 秒看一次，联网时不拿引擎锁也不拿它的锁）、`webdav`（备份传到 WebDAV；重定向自己跟，到了别处不带密码；密码只在 `webdav.json` 里，不进设置、备份、日志，也不发给窗口）、`backup`（备份格式与校验，纯函数加落盘；恢复在 `Engine::restore`）、`follow`（开着才读的内核行流：托盘网速、首页内核内存；没人看时一个连接都不留）、`meter`（托盘上的网速文字）、`probe`（测试页的网站延迟与十二项解锁判定、首页的出口 IP，**窗口进程**直接经混合端口发请求，不经托盘（只有 MCP 的网络诊断工具是在托盘里调同一套函数）；判定只认 `fetch` 闭包给的应答，认不出一律“检测失败”；网页里有访问者的 IP 和令牌，测试用的应答只能手写）、`i18n`（中英切换；`trf!` 用过的模板会登记下来，存着的旧错误显示前经 `localize` 翻成现在的语言）。托盘崩溃后内核留着，重启时凭 `run.json` 里的随机密钥接管。
- MCP 服务（`mcp`，在托盘进程里）：给 AI 工具用的 streamable HTTP，只听 127.0.0.1，缺省关。开关、端口、令牌、权限、脱敏在 `mcp.json`（0600），不进 `settings.json`，所以也不进备份；文件坏了当作全关。能转成窗口请求的工具都走 `ipc::run`，不另写一套。加工具：`tools.rs` 的 `TOOLS` 里加一项（所属权限、`write`、`destructive`、参数表），用到新的内核接口照 `guard` 的规矩办。永远不给：改 MCP 自己的任何设置、清空它的日志、内核控制密钥、两个令牌、WebDAV 密码、备份的内容或导出到别处。每次调用都记进 `mcp-log.jsonl`（两个文件约 20 MB），里面的口令、网址不看脱敏开关一律遮掉；做完托盘图标换成机器人 3 秒，敏感、高危组里改东西的另发系统通知。这些开关防误操作和无意泄漏，不是隔离，界面和文档里别说成安全隔离。release 是 `panic=abort`，这个目录里对任何输入只能回错误，不 `unwrap`、不下标取值。
- 窗口已经开着时，托盘往它的标准输入写一行叫它到前台（`WindowHandle::ensure_open`）；macOS 上系统把链接事件送给哪个进程不一定，两个进程都装了处理器。**别在开发机上发真的 `GURL` 事件或 `open clash://`、`open sing-box://`、`open cantabox://`**：处理器没接住时系统会转给默认程序（拉起过用户的 Clash Verge），验证用命令行参数或套接字 `Req::OpenLink`。
- 窗口与托盘**不能合并成一个进程里开关窗**：这是内存目标的前提。窗口崩溃不得影响代理。第二阶段起窗口经本地套接字向托盘发命令，流量/连接/日志直接读内核 Clash API；切换节点必须经托盘（mihomo 缓存按策略组名区分，多订阅会互相覆盖）。
- 窗口界面：`src/ui/mod.rs`（套接字与内核调用放后台线程，结果回 UI 线程）、`notice.rs`（底部提示条的状态机；简单的操作走 `act`/`act_then`；成功后还要处理应答的走 `ask`，自己配对 `notice::begin`/`end`，漏了就没有反馈）、`model.rs`、`traffic.rs`、`conns.rs`、`rules.rs`、`logs.rs`（纯函数带单测，界面上的判断都放这里）、`proxies.rs`（代理页，首页的当前节点也在这里算）、`icons.rs`（代理页策略组的图标：`data:` 直接解，网址由窗口进程经混合端口下载、缓存在数据目录 `icons/`；内容不可信，大小和尺寸有上限，SVG 要读本机文件的整张不画）、`updates.rs`（设置页里和更新有关的几行；窗口每次打开查一次应用新版本，托盘缓存 6 小时，`auto_check` 只管后台每天那次；安装只从更新弹窗 `updatedialog.slint` 发起）、`speed.rs`（代理页的节点下载测速：两个内核各有一条只听本机的测速入口，固定走隐藏的可选组 `CANTABOX-SPEEDTEST`（`config::speed_port` 认它，`harden` 照原样重拼，`proxy_groups` 不列它）；窗口向托盘问端口，经内核接口把组切到节点，再从 Cloudflare 下载，不动用户选着的节点。同一时刻只能测一个节点，状态在 `proxies.rs` 的 `Speeds`）、`pick.rs`（带搜索的下拉的表）、`back.rs`（从滚动事件里认触控板右滑）、`tunnels.rs`（设置里的流量隧道子页）、`settings.rs`、`mcp.rs`（设置页的 MCP 页签和日志页；令牌不进 `Bridge`，拼接入提示词时当场读 `mcp.json`）、`subs.rs`、`testpage.rs`、`sets.rs`、`addrule.rs`、`scripts.rs`、`exitip.rs`、`backups.rs`、`place.rs`（设置页、订阅页、测试页、节点集与规则集子页、连接页加规则表单、设置页的全局脚本、首页出口 IP、备份页签的接线，窗口的尺寸和位置：存在 `window.json`，只有窗口进程写）、`live.rs`（连接/规则/日志三页和首页内核内存、连接数的接线：后台线程只写共享缓冲，UI 线程每 500 毫秒看一次，别逐条投递到事件循环）。界面数据全在 `ui/bridge.slint` 的 `global Bridge` 里，Rust 用 `w.global::<crate::Bridge>()` 读写；`.slint` 只管画（`window.slint` 外壳，`home`/`proxies`/`subs`/`conns`/`rules`/`logs`/`testpage`/`settings.slint` 八页，`subedit`、`sets`、`tunnels`、`mcplog.slint` 四个子页，`configview.slint`、`mcp.slint` 是设置页的“最终配置”、MCP 页签，`pick.slint` 是下拉框，`rows.slint` 是设置页和子页共用的行，`notice.slint` 提示条，`coredown.slint` 内核没跑时四页共用的空状态，`theme.slint` 颜色，`widgets.slint` 公共控件）。线条图标的路径都在 `widgets.slint` 的 `Icons` 里，别在页面里另写。自绘控件要自己补 `accessible-role`、名称和键盘焦点。换页是一帧里全换好的，别加淡入：旧页留不下来，会先露出一块空的底色，看着是闪一下。过渡的时长只用 `Theme.quick`、`Theme.slide`（系统里选了减弱动态效果时是 0），过渡 0 到 1 的进度、不直接过渡颜色（不然换主题时慢半拍）；列表原地换数据，行里的过渡要认准还是不是同一个东西；不做一直在动的：macOS 上每一帧都是整窗重画。唯一的例外是有新版本时侧栏的呼吸灯（用户要的，`assets/pulse/` 的 SVG 帧，点过一次或系统减弱动态效果时停住）。订阅页和连接页行尾的小图标共用 `RowIcon`，大小一起改。行内确认一律“确认…”在左、“取消”在最右并盖住原按钮的位置，同一处快速点两下不能把事情做成；外面包一层 `Escape`（`SettingRow` 这类行自己就是），按 Esc 等于“取消”。菜单栏和 ⌘ 快捷键在 `window.slint` 的 `MenuBar` 里，Windows、Linux 不显示菜单，快捷键照样有。主题（暗色、亮色、跟随系统）只看 `Theme.light` 一处，自带控件的 `Palette` 绑在它上面，macOS 标题栏走 `macos::set_chrome`；系统外观从 Slint 的内部接口读（`answer_system_light`），升级 Slint 时要看一眼；Windows 上汉字的备用字体也要自己指定（`prefer_han_fonts`，用的是不稳定接口），不然简体字画出来是空的。
- 侧栏顶上是固定的应用图标和名字，不随状态变；内核在不在跑、靠什么接管（没接管标黄）、什么模式看底部那几行。
- 选了就存的下拉框用 `ui/pick.slint` 的 `Choice`（不接滚轮，最多 6 项），不用自带的 `ComboBox`（`widgets.slint` 的 `Select`）：它有焦点时在上面滚一格就换一项并当作用户选了，没有属性关得掉，盖一层会连点击一起挡掉（定时备份滚几格就关了）。`Select` 只留给选了不立刻生效的地方（表单、要按“应用”的网卡）。选项多、要搜索的（连接页的出口、首页的组和节点）用 `PickBox`，表由 `src/ui/pick.rs` 按 `kind` 在打开时现算，开着时后台刷新不换它。
- 首页看的组（`State.home_group`）和代理页看的组（`State.group`）各记各的。
- 加二级页要接进后退，容易漏：`window.slint` 的 `second-level`、`go-back`（页上的“返回”和它走同一个 `leave-…`）、`changed page` 里的复位。编辑订阅在订阅页里面，够不着，经 `Bridge.back` 当作按 Esc。
- `on_winit_window_event` 一个窗口只能挂一个（再挂会顶掉前一个）：热键录入、鼠标后退侧键、macOS 触控板右滑都在 `ui/settings.rs` 的 `watch_keys` 里。
- `src/main.rs` 只做参数分发；`slint::include_modules!()` 把 `ui/app.slint`（由 `build.rs` 编译，再 re-export `window.slint`、`tray.slint`）生成的 `MainWindow`、`TrayApp` 暴露在 crate 根，其他模块用 `crate::MainWindow` 引用。
- 托盘在 `.slint` 里是 `SystemTrayIcon` 根组件，不是 Rust 里建的菜单。菜单和热键的动作做完经 `platform::notify` 发系统通知；开发实例和单测不发，别绕过这道判断。每秒会变的属性（`title`、`icon`、`tooltip` 用的）不能在 `Menu {}` 里读：菜单里读到的属性一变，整个菜单就重建，正打开着的会被关掉。菜单宽度不能随节点名变：会变的字都过 `tray::text` 里的 `fit`。macOS 上带动作的菜单项 `enabled: false` 不起作用（Slint 没关 `NSMenu` 的自动启用），不许点的要在处理里挡住。macOS 的两行网速不走 `title`（换行时上面一行被裁掉），由 `macos::show_speed` 直接给状态栏按钮设；左键点图标出的也是菜单，图标由系统代管，应用收不到点击。
- 窗口进程强制 `winit` + `software` 渲染器（比 femtovg 省约 70 MB），环境变量 `SLINT_BACKEND` 可覆盖；改渲染器要重新量内存。
- macOS：托盘进程不占 Dock，靠 `Info.plist` 的 `LSUIElement`（只在启动后改激活策略的话，应用再被打开一次时系统会提回普通应用，出两个 Dock 图标）；窗口进程经 `platform::macos::regular_app` 在选后端时声明自己是普通应用。不在安装包里的托盘另外还要 `set_accessory`，**必须在事件循环启动后**用 `Timer::single_shot(ZERO, …)` 设置，否则被 winit 改回 Regular。平台专有代码放 `src/platform/<平台>.rs`，用 `cfg` 提供其他平台的空实现，调用处不写 `cfg`。

**核心约束**（实现时容易违背）：

- 订阅处理流程单一入口：拉取 → 解析 → 覆写 → 全局脚本 → 写入客户端设置 → 拆出中转节点 → 内核自检 → 启动/重载；失败换回上一份可用配置。端口、TUN、控制接口、密钥在脚本之后写入，脚本改不了。
- 兼容模式：哪些节点交给 sing-box 由**一张表**决定，加协议就加一行。mihomo 里中转节点换成同名 socks5 且**一律 `udp: true`**（`udp: false` 在规则模式会直连，泄漏真实 IP，实测过）；sing-box 用 `auto_detect_interface`，不写死网卡名。
- 写给 mihomo 的配置一律经 `config::to_mihomo` 写成 JSON：serde_yaml_ng 重新输出 YAML 会丢掉 `"1_000"`、`"2024-01-01"` 这类字符串的引号，内核读成数字、日期。外来的 YAML 先过 `config::check_size`（别名展开能撑爆内存）。
- 流量不许悄悄直连：mihomo 把节点不收的 UDP 接着往下匹配规则，都不中就直连，所以有兜底的配置末尾另接一条（`config::end_rules`）。用户在规则页三选一（`Settings.leftover_udp`）：缺省 `reject` 接 `MATCH,REJECT`；`proxy` 同样接它，另给节点和节点集强制打开 UDP，打不开的照样拦；`direct` 接 `MATCH,DIRECT`。节点集不能用 `override: {udp: true}`：集里有一个老 snell 整个集就变空，用它的组退回直连（实测）；只能用 `override-expr` 写 `config::FORCE_UDP`，客户端和服务都只放行这一句原文，改它要让 `service::PROTO` 加一。从直连改走时要断开已有的直连 UDP 会话（`Engine::set_leftover_udp`）。TUN 两种内核都强制接管 IPv6。停旧起新期间没有断网保护是取舍，写在设置页和 README 里。旁路由下的设备反过来：内核没在跑就该断网，所以内核自己退出、服务收到 SIGTERM（重装、更新内核）都不还原系统，还原只走 `Stop` 请求、不带旁路由的 `Start` 和卸载脚本、`prerm`；引擎换内核时也别先发 `Stop`（见 `Engine::make_way`）。
- 超集订阅格式（`docs/subscription-format.md`）里 `cantabox` 键交给 mihomo 前要去掉；订阅 UA 对 mihomo/sing-box 类型不能含 `cantabox`。
- 安全：服务只信安装它的用户，会写文件/对外监听的字段由服务再次强制覆盖；订阅 URL 等同密码，日志里只显示域名。
- 持久化：设置一个文件、订阅各一个文件，不用数据库；不拆 workspace，单 crate 按模块划分。

## 代码风格

- 给用户看的文字要有中英两份：Rust 里用 `tr!("中文", "English")`、`trf!`，`.slint` 里用 `@tr("中文")` 并在 `translations/en/LC_MESSAGES/cantabox-gui.po` 加英文（`every_tr_string_has_english` 会查 `.slint` 的缺漏，Rust 侧没有检查）。`tr!` 不能放进 `const`。
- 注释与文档用中文，写“为什么”（平台坑、实测结论），不复述代码。
- 刻意的简化必须留 `// ponytail:` 注释，写明上限与升级路径（例：`tray.rs` 的临时锁目录，第二阶段换正式数据目录）。要找债务：`grep -rn "ponytail:" src`。
- 单测写在同文件 `#[cfg(test)] mod tests`；涉及进程/文件锁的行为要测“被外部杀掉/锁释放”的边界，不只测正常路径。
- 新依赖要有理由：先看 Slint 与标准库（如 `File::try_lock`）能否解决。
- 不要把凭据、订阅地址、服务器 IP 写进仓库；验证用凭据只放 `spikes/relay/local.env`。
