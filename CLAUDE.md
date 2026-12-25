# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目

用 Rust + Slint 写的桌面代理客户端，双内核（mihomo 为主；sing-box 跑 sing-box 订阅，并给 naive/snell 等 mihomo 不支持的节点做本地中转），目标平台 Windows / Linux / macOS，GPL-3.0。起因是 Clash Verge 的 WebView 占内存大，所以**关窗后内存必须全部还给系统**是第一约束。

设计文档是唯一的需求来源：`docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`（标记：**[定]** 用户定的、**[提]** 提议可改、**[验]** 待验证）。动手前先读对应章节；实现与设计冲突时改文档并说明，不要悄悄偏离。阶段计划在 `docs/superpowers/plans/`，实测结论在 `docs/superpowers/phase1/report.md`（里面有会推翻设计的实测，如 `udp: false` 会泄漏真实 IP）。

当前进度：第一阶段（托盘 + 窗口双进程骨架、内存实测、兼容模式验证）与第二阶段 2a（mihomo 订阅、内核、系统代理、最简订阅页）已在 macOS 完成，报告见 `docs/superpowers/phase2/report.md`；Windows/Linux 未测。2b-A（CantaBox 订阅类型与兼容模式：naive/snell 节点经 sing-box 中转）已在 macOS 完成，报告见 `docs/superpowers/phase2/report-2b-a.md`。2b-B（sing-box 订阅类型，sing-box 当主内核）已在 macOS 完成，报告见 `docs/superpowers/phase2/report-2b-b.md`。3a（TUN 服务，macOS：LaunchDaemon 常驻、托盘经 Unix 套接字让它启动内核）已在 macOS 完成，报告见 `docs/superpowers/phase3/report-3a.md`（含真机验证、未验证项与欠账）。3b（Linux：systemd + pkexec；Windows：SCM + 命名管道 ACL + UAC）已写完，报告见 `docs/superpowers/phase3/report-3b.md`：**开发机只有 macOS，Linux/Windows 的服务代码只通过了三平台编译、脚本生成逻辑的单测与 Linux 安装脚本的带桩运行，没有在真机上跑过**，未验证清单在报告里；改这些代码时别把“能编译”当成“能用”。第四阶段拆成 4a（外壳、首页、代理页、订阅页）、4b（连接、日志、规则）、4c（设置页与订阅页补全）。4a 已在 macOS 完成，报告见 `docs/superpowers/phase4/report-4a.md`（新界面上的系统代理开关没点过，Windows/Linux 界面没看过）。4b 已在 macOS 完成，报告见 `docs/superpowers/phase4/report-4b.md`（Windows/Linux 没看过）。4c（设置页、订阅页补全、亮色主题、英文、控制接口过滤代理）已在 macOS 完成，报告见 `docs/superpowers/phase4/report-4c.md`（TUN 下经过滤代理可用、从设置页卸载服务，由用户在本机确认；未验证项在报告里）。第五阶段拆成 5a（全局脚本）、5b（开机启动、静默启动、托盘切节点、热键）、5c（内核更新、备份恢复）、5d（测试页）。5a 已在 macOS 完成，报告见 `docs/superpowers/phase5/report-5a.md`（TUN 下、Windows/Linux 没试过）。5b（开机启动、静默启动、托盘切节点、热键）已在 macOS 完成，报告见 `docs/superpowers/phase5/report-5b.md`（热键触发、开机启动、设置页开关由用户在本机确认；窗口内存没量；Windows/Linux 没跑过）。5c（内核更新、备份恢复）已在 macOS 完成，报告见 `docs/superpowers/phase5/report-5c.md`（装了 TUN 服务时的内核更新没试过；Windows/Linux 没跑过）。5d（测试页：网站延迟、六项解锁检测）已在 macOS 完成，报告见 `docs/superpowers/phase5/report-5d.md`（只在直连模式、加拿大出口下跑过；Windows/Linux 没跑过）。第六阶段拆成 6a（macOS 安装包）、6b（GitHub 仓库与 Actions，Windows、Linux 包）、6c（应用内检查更新）。6a 已完成，报告见 `docs/superpowers/phase6/report-6a.md`（从包里装 TUN 服务、下载后首次打开没试过）。6b（GitHub 仓库与 Actions、Windows 与 Linux 安装包）已完成，报告见 `docs/superpowers/phase6/report-6b.md`（仓库公开在 `KnifelfStudio/cantabox-gui`，历史改写过：测试服务器 IP 换成 `203.0.113.1`，提交邮箱用匿名邮箱；Linux、Windows 的单测、装包、起应用、卸载在 Actions 上跑过，TUN 授权、系统代理、界面外观仍没在真机看过）。6c（应用检查更新，以及更换 TUN 服务里的旧副本）已完成，报告见 `docs/superpowers/phase6/report-6c.md`（真机上重装服务、打开下载页、真实窗口里点新按钮都没试过）。最终审计的问题已修完（端口被占时 mihomo 假启动、注销关机不关系统代理、provider 覆盖配置等），报告见 `docs/superpowers/phase6/report-audit-fixes.md`（三平台 CI 通过，Windows 没在真机上用过；装过 TUN 服务的要重装一次）。二次审计的问题也已修完（EasyTier 节点与 wireguard 端点能让订阅方反向连进来、订阅能换掉共用的地理数据、关系统代理时误关别人的等），报告见 `docs/superpowers/phase6/report-audit2-fixes.md`（三平台 CI 通过，Windows、Linux 没在真机上用过；TUN 服务又要重装一次）。第七阶段（补齐与 Clash Verge Rev 对照出的缺口，随 0.2.0 发布）的 7a–7f 都已完成，设计见 `docs/superpowers/specs/2026-12-24-phase7-verge-parity-design.md`，各阶段做了什么、没验证什么见 `docs/superpowers/phase7/report-7a.md` 到 `report-7f.md`。三平台 CI 和六个安装包的打包、冒烟都通过了（见 `report-7f.md` 最后一节），真机在一台 Mac 上过了主要部分，结果和跳过的见 `docs/superpowers/phase7/report-machine.md`；完整的检查按顺序排在 `docs/superpowers/phase7/machine-checklist.md`，Windows、Linux 的单独在后面。`service::PROTO` 是 6、备份格式是 2（后来升到 3），都是这一阶段加的；装过 TUN 服务的要重装一次。按用户视角做了一轮易用性整改，随 0.2.1 发布（19 条：提示条、进行中状态、添加订阅、全局模式不再等于直连、空状态、编辑草稿、撤销规则、下载进度与取消、托盘操作发系统通知等），设计见 `docs/superpowers/specs/2026-12-25-ux-feedback-design.md`（和前面几份说法不同的以它为准），报告见 `docs/superpowers/phase7/report-ux-feedback.md`（在离屏窗口里走过一遍；真实窗口、真的系统通知、Windows/Linux 没看过）。用过 0.2.1 之后又提了 13 条整改（首页总流量、托盘两行网速、看订阅地址、规则开关、多个全局脚本、`cantabox://`、Windows 选装位置等），代码在分支 `wantfix-round`，设计见 `docs/superpowers/specs/2026-12-25-wantfix-design.md`（和前面几份说法不同的以它为准），报告见 `docs/superpowers/phase7/report-wantfix.md`（真实窗口、Windows 安装程序、Windows/Linux 没试过）。备份格式升到 3，`service::PROTO` 没变。改了升级、安装包或提权脚本，要在分支上手动跑一次 `release.yml`（它们的冒烟脚本只在那里跑，不打标签不会发布）。下一步：做清单第六节（从真的 0.2.0 发布升级）；有机器时补 3b 的真机验证。后续阶段见设计文档 §12。

## 命令

```sh
cargo build --release                 # release 配置：opt-level=s, LTO, strip, panic=abort（内存指标以此为准）
cargo run -- ui                       # 直接起窗口进程；无参数或 `clash://…` = 托盘进程；其他参数报错退出码 2（`service --owner-uid <uid>` 只能由安装的服务调用，非 root 会拒绝；`finish-upgrade` 只由应用内升级自己起，任务从标准输入来）
scripts/dev-ui.sh                     # 隔离 HOME + 假订阅起托盘和窗口看界面（端口 17890），关窗即结束；DEV_EMPTY=1 看空状态。带 CANTABOX_DEV=1：系统代理、TUN 开关不碰本机。自己起托盘时也必须带它并隔离 HOME，否则会停掉正在用的那个 CantaBox 的内核
cargo test                            # 全部单测（tray 测试会起 /bin/sleep 和 kill，仅 Unix）。测试要端口用 `kernel::free_port`，别自己绑 0 号端口再放开：同时在起子进程的话，刚放开的端口还在它手里
cargo test tray::tests::lock_is_exclusive_and_released_on_drop   # 单个测试
cargo clippy --all-targets && cargo fmt
scripts/check-cross.sh                # 对 Linux、Windows 目标做 cargo check（含测试代码），改了平台相关代码必跑；CROSS_CMD=clippy 换成 clippy

scripts/measure-run-macos.sh [winit-femtovg|winit-software]      # 托盘/开窗/关窗三个内存点，需终端有辅助功能权限
CANTABOX_MIHOMO=/path/to/mihomo cargo run   # 内核位置：该环境变量 → <数据目录>/bin（应用内更新放这里）与可执行文件同目录里版本高的那个；开发时可指向 spikes/relay/bin/mihomo
scripts/package-macos.sh [arm64|x64]  # macOS 安装包到 dist/（内核版本在 packaging/kernels.lock；图标改 assets/icon.svg，托盘另外两种状态改 assets/tray-{off,tun}.svg，再跑 swift packaging/icon.swift 出各个 PNG 与 ico）
scripts/package-linux.sh [x64|arm64]  # deb 与 AppImage，只能在 Linux 上跑；package-windows.sh 同理（Git Bash + NSIS）。smoke-* 会装卸软件并真的升级一次，只在 CI 上跑（release.yml，推分支不触发，可手动运行）
# CI：推送即在三平台跑测试（.github/workflows/ci.yml）；依赖漏洞每周扫一次，Cargo.lock 变了也扫（audit.yml）；推 v<版本> 标签出全部安装包并建草稿发布（release.yml）
# 打标签前先改 Cargo.toml 的版本号：应用检查更新和“TUN 服务过期”都靠比版本号
scripts/measure.sh <pid>              # macOS footprint / Linux PSS，输出 MB；Windows 用 measure.ps1 -ProcId <pid>
```

兼容模式验证脚本在 `spikes/relay/`（`./run.py <case>`，TUN 类要 `sudo` 且先退出 Clash Verge）。需要自己准备 `local.env` 和 `bin/{mihomo,sing-box}`，都不入库；这是一次性验证，不是应用代码。

## 架构（需要跨文件才能看懂的部分）

**一个可执行文件，按参数分四种运行方式**（设计 §7）：

| 参数 | 进程 | 说明 |
|---|---|---|
| 无，或 `clash://…` | 托盘 | 常驻、单实例（`tray.lock` 文件锁，进程被杀自动释放，不能改成“文件存在”判断）；以后承载设置、订阅处理流程、内核看护 |
| `ui` | 窗口 | 由托盘 `WindowHandle` 拉起，关窗 = 事件循环退出 = 进程退出，内存才会还给系统 |
| `service --owner-uid <uid>`（macOS、Linux）/ `--owner-sid <sid>`（Windows） | root/SYSTEM | TUN 用，只负责启动/重载/停止内核（macOS 上还随内核改/还原系统 DNS）；由 LaunchDaemon / systemd / SCM 拉起，非 root 直接退出，不要手动运行 |
| `finish-upgrade` | 收尾进程 | 应用内升级时由托盘用旧版程序拉起：等托盘退出、打开新版、等它报到，等不到就换回旧的 |

- 平台专有代码：`platform.rs` 是门面（调用处只写 `platform::…`、不写 `cfg`），背后是 `macos.rs`、`linux.rs`、`windows.rs`；三者生成脚本/unit/plist/SDDL 的纯函数在所有平台都编译并带单测，只有真正调系统的几行用 `cfg`。托盘的退出清理在 `platform::on_exit`（Unix：`atexit` + 信号；Windows：隐藏窗口接会话结束消息），注销、关机不会走菜单里的退出。TUN 服务的安装者在 `service::Opts.owner` 里是字符串（Unix 的 uid / Windows 的 SID）；Unix 上校验靠套接字权限 + `SO_PEERCRED`/`LOCAL_PEERCRED`，Windows 上靠管道 DACL。
- 热键（5b，`hotkey.rs`）：组合键解析与录入是纯函数；注册在托盘的 UI 线程（`Registrar`，事件循环起来后建）；窗口录入认物理键位（winit 事件钩子），不能用 Slint 的字符。开机启动项的生成函数在三个平台模块里，窗口进程直接调 `platform::set_autostart`，不经托盘。
- 模块分工（2a）：`store`（数据目录、设置、订阅文件、`run.json`）、`subscription`（拉取与内容判断；地址检查 `check_url` 窗口和引擎共用；`hide_urls` 把一段话里的网址只留域名，会出现在锁屏、菜单、日志里的文字都要过它）、`config`（订阅 + 设置 → mihomo 配置，纯函数）、`script`（QuickJS 按顺序跑几个全局脚本，合计最多 5 秒，纯函数；清单在 `Settings.scripts`，内容在 `scripts/<编号>.js`，编号 `script` 是老的 `script.js`，它的开关要照旧写回 `Settings.script`，升级失败退回旧版靠它；引擎在 `config::build*` 之前经 `config::customize` 依次并全局覆写、订阅覆写、跑脚本，托盘每 2 秒经 `Engine::poll_custom` 看这些改没改，应用过就让 `Status.applied` 加一，窗口靠它重读规则；看护内核的 `tick` 和要联网的 `update_due`、`auto_test` 在两个线程里，后者再慢也不耽误看护）、`config::without`（在脚本之后去掉停用的规则；兜底的 `MATCH` 和我们插的 sing-box 直连不许停用，`Engine::set_rule` 和这里两处都挡，少了兜底的流量会直连）、`overlay`（覆写文件的解析、合并，以及“加规则”按文本插一行，纯函数；改的是用户手写的文件，不能解析后重新序列化）、`deeplink`（解析 `clash://`、`cantabox://` 链接，纯函数；内容来自任意网页，报错和日志里不许带链接）、`kernel`（进程、自检、Clash API；要节点信息用 `Api::nodes`，`/proxies` 里没有节点集里的节点；起内核前按 `config::entries` 逐个查入口端口，因为 mihomo 绑不上不报错；进程一起来就经回调落盘到 `run.json`，免得等应答时托盘没了留下孤儿）、`engine`（托盘进程的核心，所有改配置的操作走 `Engine::try_apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为可用配置；mihomo 订阅走热重载，入口端口或局域网开关变了（`same_entries`）和 sing-box 订阅只能停旧起新）、`ipc`（窗口 → 托盘套接字，每条请求带令牌；待确认的链接完整地址只在托盘里，窗口只拿到编号、域名、名称；存着的订阅地址只有在编辑页点了小眼睛才经 `SubUrl` 给窗口，收起、切页、保存后要清掉）、`sysproxy`（设置与读现状；引擎只经 `engine::host` 给的 `ProxyCtl` 用它，开发实例里是空操作；`Watch` 判断要不要设回去，托盘在第三个线程里每 10 秒经 `Engine::watch_proxy` 看一次；同一个线程经 `Engine::watch_lan` 看局域网地址变没变：mihomo 对局域网是按地址逐个监听的，不能听通配地址，`lan-allowed-ips` 不管 UDP）、`sysdns`（TUN 开着时的系统 DNS，只由服务调用）、`guard`（TUN 服务里的控制接口过滤代理，内核接口新增用法要同时加放行清单并让 `service::PROTO` 加一）、`mask`（最终配置发给窗口前遮盖密码）、`update`（查 GitHub、下载校验、换内核文件与换回，编排在 `Engine::update_kernel`；`Watch` 管进度与取消，取消不算失败）、`upgrade`（应用内升级：按装法挑安装包、换上、收尾与退回；能做完的都在托盘退出之前做完，换不了的装法只给发布页；信任的是 GitHub 的 TLS 和摘要，不是签名）、`geo`（地理数据更新；mihomo 热重载不重读这些文件，换完要重启内核，装了服务的两边一起换）、`chores`（定时备份、自动检查上次做到哪了，落在 `chores.json`；托盘在第四个线程里每 10 秒看一次，联网时不拿引擎锁也不拿它的锁）、`webdav`（备份传到 WebDAV；重定向自己跟，到了别处不带密码；密码只在 `webdav.json` 里，不进设置、备份、日志，也不发给窗口）、`backup`（备份格式与校验，纯函数加落盘；恢复在 `Engine::restore`）、`follow`（开着才读的内核行流：托盘网速、首页内核内存；没人看时一个连接都不留）、`meter`（托盘上的网速文字）、`probe`（测试页的网站延迟与十二项解锁判定、首页的出口 IP，**窗口进程**直接经混合端口发请求，不经托盘；判定只认 `fetch` 闭包给的应答，认不出一律“检测失败”；网页里有访问者的 IP 和令牌，测试用的应答只能手写）、`i18n`（中英切换；`trf!` 用过的模板会登记下来，存着的旧错误显示前经 `localize` 翻成现在的语言）。托盘崩溃后内核留着，重启时凭 `run.json` 里的随机密钥接管。
- 窗口已经开着时，托盘往它的标准输入写一行叫它到前台（`WindowHandle::ensure_open`）；macOS 上系统把链接事件送给哪个进程不一定，两个进程都装了处理器。**别在开发机上发真的 `GURL` 事件或 `open clash://`、`open cantabox://`**：处理器没接住时系统会转给默认程序（拉起过用户的 Clash Verge），验证用命令行参数或套接字 `Req::OpenLink`。
- 窗口与托盘**不能合并成一个进程里开关窗**：这是内存目标的前提。窗口崩溃不得影响代理。第二阶段起窗口经本地套接字向托盘发命令，流量/连接/日志直接读内核 Clash API；切换节点必须经托盘（mihomo 缓存按策略组名区分，多订阅会互相覆盖）。
- 窗口界面：`src/ui/mod.rs`（套接字与内核调用放后台线程，结果回 UI 线程）、`notice.rs`（底部提示条的状态机；简单的操作走 `act`/`act_then`；成功后还要处理应答的走 `ask`，自己配对 `notice::begin`/`end`，漏了就没有反馈）、`model.rs`、`traffic.rs`、`conns.rs`、`rules.rs`、`logs.rs`（纯函数带单测，界面上的判断都放这里）、`settings.rs`、`subs.rs`、`testpage.rs`、`sets.rs`、`addrule.rs`、`scripts.rs`、`exitip.rs`、`backups.rs`（设置页、订阅页、测试页、节点集与规则集子页、连接页加规则表单、规则页的全局脚本、首页出口 IP、备份页签的接线）、`live.rs`（连接/规则/日志三页和首页内核内存、连接数的接线：后台线程只写共享缓冲，UI 线程每 500 毫秒看一次，别逐条投递到事件循环）。界面数据全在 `ui/bridge.slint` 的 `global Bridge` 里，Rust 用 `w.global::<crate::Bridge>()` 读写；`.slint` 只管画（`window.slint` 外壳，`home`/`proxies`/`subs`/`conns`/`rules`/`logs`/`testpage`/`settings.slint` 八页，`subedit`、`configview`、`sets.slint` 三个子页，`notice.slint` 提示条，`coredown.slint` 内核没跑时四页共用的空状态，`theme.slint` 颜色，`widgets.slint` 公共控件）。自绘控件要自己补 `accessible-role`、名称和键盘焦点。行内确认一律“确认…”在左、“取消”在最右并盖住原按钮的位置，同一处快速点两下不能把事情做成。主题（暗色、亮色、跟随系统）只看 `Theme.light` 一处，自带控件的 `Palette` 绑在它上面，macOS 标题栏走 `macos::set_chrome`；系统外观从 Slint 的内部接口读（`answer_system_light`），升级 Slint 时要看一眼；Windows 上汉字的备用字体也要自己指定（`prefer_han_fonts`，用的是不稳定接口），不然简体字画出来是空的。
- `src/main.rs` 只做参数分发；`slint::include_modules!()` 把 `ui/app.slint`（由 `build.rs` 编译，再 re-export `window.slint`、`tray.slint`）生成的 `MainWindow`、`TrayApp` 暴露在 crate 根，其他模块用 `crate::MainWindow` 引用。
- 托盘在 `.slint` 里是 `SystemTrayIcon` 根组件，不是 Rust 里建的菜单。菜单和热键的动作做完经 `platform::notify` 发系统通知；开发实例和单测不发，别绕过这道判断。每秒会变的属性（`title`、`icon`、`tooltip` 用的）不能在 `Menu {}` 里读：菜单里读到的属性一变，整个菜单就重建，正打开着的会被关掉。菜单宽度不能随节点名变：会变的字都过 `tray::fit`。macOS 的两行网速不走 `title`（换行时上面一行被裁掉），由 `macos::show_speed` 直接给状态栏按钮设；左键点图标出的也是菜单，图标由系统代管，应用收不到点击。
- 窗口进程强制 `winit` + `software` 渲染器（比 femtovg 省约 70 MB），环境变量 `SLINT_BACKEND` 可覆盖；改渲染器要重新量内存。
- macOS：托盘进程要 `Accessory`（不占 Dock），**必须在事件循环启动后**用 `Timer::single_shot(ZERO, …)` 设置，否则被 winit 改回 Regular。平台专有代码放 `src/<platform>.rs`，用 `cfg` 提供其他平台的空实现，调用处不写 `cfg`。

**后续阶段的核心设计约束**（实现时容易违背，详见设计文档）：

- 订阅处理流程单一入口：拉取 → 解析 → 覆写 → 全局脚本 → 写入客户端设置 → 拆出中转节点 → 内核自检 → 启动/重载；失败换回上一份可用配置。端口、TUN、控制接口、密钥在脚本之后写入，脚本改不了。
- 兼容模式：哪些节点交给 sing-box 由**一张表**决定（§6），加协议就加一行。mihomo 里中转节点换成同名 socks5 且**一律 `udp: true`**（`udp: false` 在规则模式会直连泄漏）；sing-box 用 `auto_detect_interface`，不写死网卡名。
- 超集订阅格式（§5）里 `cantabox` 键交给 mihomo 前要去掉；订阅 UA 对 mihomo/sing-box 类型不能含 `cantabox`。
- 安全（§8）：服务只信安装它的用户，会写文件/对外监听的字段由服务再次强制覆盖；订阅 URL 等同密码，日志里只显示域名。
- 持久化：设置一个文件、订阅各一个文件，不用数据库；不拆 workspace，单 crate 按模块划分。

## 代码风格

- 给用户看的文字要有中英两份：Rust 里用 `tr!("中文", "English")`、`trf!`，`.slint` 里用 `@tr("中文")` 并在 `translations/en/LC_MESSAGES/cantabox-gui.po` 加英文（`every_tr_string_has_english` 会查 `.slint` 的缺漏，Rust 侧没有检查）。`tr!` 不能放进 `const`。
- 注释与文档用中文，写“为什么”（平台坑、实测结论），不复述代码。引用实测依据时指向 `docs/superpowers/phase1/report.md`。
- 刻意的简化必须留 `// ponytail:` 注释，写明上限与升级路径（例：`tray.rs` 的临时锁目录，第二阶段换正式数据目录）。要找债务：`grep -rn "ponytail:" src`。
- 单测写在同文件 `#[cfg(test)] mod tests`；涉及进程/文件锁的行为要测“被外部杀掉/锁释放”的边界，不只测正常路径。
- 新依赖要有理由：先看 Slint 与标准库（如 `File::try_lock`）能否解决。
- 不要把凭据、订阅地址、服务器 IP 写进仓库；验证用凭据只放 `spikes/relay/local.env`。
