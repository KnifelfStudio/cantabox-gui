# 第三阶段 3b：Linux 与 Windows 的 TUN 服务设计

日期：2026-12-23　状态：已按“全程自主”实现并写完报告（用户睡前交代“别问我了”，所以下面所有选择都是我定的，标 **[提]**）。实现中改过设计的地方已在正文里更正，不另列　上位文档：`2026-12-22-phase3a-tun-service-design.md`、`2026-12-21-cantabox-gui-design.md` §7、§8

**环境限制，先说在前面**：开发机只有 macOS，没有 Linux/Windows 机器，Docker 也没有可用的守护进程。所以本阶段的 Linux、Windows 代码只做到“三个平台都能编译、安装脚本与配置文件的生成逻辑有单测、能在 macOS 上做的解析检查都做了”，**没有一行在真机上跑过**。每一项未验证的内容都写在 `phase3/report-3b.md` 里，别把“编译通过”当成“能用”。

## 1. 目的与边界

3a 在 macOS 上把“root 服务 + 托盘经本地套接字指挥”做通了。3b 在 Linux、Windows 上做同样的事：一次提权安装，之后开关 TUN、切订阅、更新订阅都不再弹授权框。协议（`service::Req/Resp`）、`harden`、引擎、托盘菜单都不变，**只换三样东西**：怎么安装与卸载、怎么常驻、怎么认出“来的是安装者”。

**不做**：签名与打包（第六阶段）、kill switch、多用户机器、服务代理控制接口（第四阶段评估）、`/etc` 之外的发行版适配（openrc、runit 等没有 systemd 的系统一律报“需要 systemd”）。

## 2. 方案

| 方案 | 结论 |
|---|---|
| **A. 每个平台一个模块，只把“安装脚本 / 常驻 / 身份校验”做成平台实现，其余（协议、`harden`、引擎）原样共用（选定）** | 改动面最小；3a 的测试继续有效 |
| B. 抽一个 `trait ServiceBackend`，三个平台各一个实现 | 只有三个实现、调用点只有两处，trait 多出来的是间接而不是功能；排除 |
| C. Windows 用任务计划程序（以 SYSTEM 开机运行）代替 SCM | 不用引入 `windows-service`，但没有“被杀后自动拉起、停止通知”，kill 之后不拉起就等于 TUN 死掉；排除 |
| D. Linux 用 `sudo`/`su` 终端提权 | 托盘没有终端，没法输入密码；`pkexec` 是 polkit 的标准入口，桌面发行版都带 |

## 3. 共用部分的改动

- **平台门面** `src/platform.rs`：`pub use` 当前平台的模块（`macos.rs`、`linux.rs`、`windows.rs`），调用处（`main.rs`、`engine.rs`）只写 `platform::…`，不写 `cfg`。三个模块的纯函数（脚本、unit、plist、SDDL 的生成）在所有平台都编译并带单测，只有真正调系统的几行用 `cfg`，所以在 macOS 上就能测 Linux 的安装脚本能不能被 `sh -n` 解析、Windows 的 PowerShell 引号规则对不对。
- **身份**：`Opts.owner_uid: u32` 改成 `owner: String`——Unix 上是 uid，Windows 上是 SID。命令行：`service --owner-uid <uid>`（macOS/Linux，3a 装好的 plist 照常有效）或 `service --owner-sid <sid>`（Windows）。校验只放行纯数字或 `S-1-` 开头的数字串，因为这个值会被拼进 unit/binPath。
- **状态判断** `service::state`：不再先 `exists()` 再连，而是直接连并按错误分类（`NotFound` → 未安装，`PermissionDenied` → 别的用户，其余 → 没响应）。Windows 命名管道没有“文件在不在”这回事，这样三个平台一个写法。**顺带还 3a 的账**：`NotFound` 时再看一眼系统服务有没有注册过（macOS 的 plist 或服务目录、Linux 的 unit 或服务目录、Windows 的服务目录），注册过就报“没响应”而不是“未安装”，托盘因此仍给出“卸载 TUN 服务”——3a 报告里“安装失败后留下空目录，界面清不掉”的问题随之消失。
- **`harden`**：`STRIPPED` 补 `iptables`（Linux：root 下 mihomo 会自己装 iptables 规则，指向我们已经删掉的 redir/tproxy 端口，等于把流量黑洞化）与 `external-controller-pipe`（Windows：命名管道控制接口，不受 `external-controller` 约束）。3a 的 `ponytail:` 注释据此改写。
- **内核进程**：服务起内核时 `env_clear` 会丢掉两样东西，各给对应平台补回：Windows 的 `SystemRoot`（Go 程序没有它找不到系统库）；Linux 的 `PATH`（Go 的 `exec.LookPath` 在 PATH 为空时找不到 `ip`、`resolvectl`，TUN 配路由与 DNS 可能悄悄失败），给固定的系统目录，不来自调用方。两条都是按平台惯例推的，**没有真机验证是否必需**。
- **内核绑在服务上**：`platform::bind_to_service(&Child)`，服务起内核后调用。Unix 上是空操作（launchd 清进程组、systemd 清控制组）；Windows 上放进 Job Object。绑不上就杀掉内核并报错，不留下没人管的 SYSTEM 内核。

## 4. Linux **[提]**

| 项 | 值 |
|---|---|
| 服务目录 | `/opt/cantabox/`，root:root 0755；`bin/` 放 `cantabox-gui`、`mihomo`、`sing-box`（以及 sing-box 旁边的 `libcronet*`，设计 §10），`mihomo/`、`singbox/` 是内核家目录（0700） |
| 套接字 | `/run/cantabox-gui.sock`，root 创建后 chown 给安装者、0600，对端 euid 核对——与 macOS 完全同一份代码（`peer_creds` 在 Linux 上走 `SO_PEERCRED`） |
| 常驻 | systemd：`/etc/systemd/system/cantabox-gui.service`，`ExecStart=/opt/cantabox/bin/cantabox-gui service --owner-uid <uid>`，`Restart=always`、`RestartSec=1`，`WantedBy=multi-user.target`，`enable` 后 `restart`（重装即升级）。默认的 `KillMode=control-group` 让内核随服务一起停，对应 macOS 上 launchd 清子进程 |
| 提权 | `pkexec /bin/sh -c '<脚本>'`，脚本经命令行内联传入、不落临时文件（同 3a §4.1 的理由）。退出码 126 = 用户关掉了授权框，127 = 没有认证代理或没授权。授权框的文字是 pkexec 的通用文案，改不了：自定义要装 polkit 策略文件，而装它本身就需要 root |
| 复制用户家目录里的地理数据 | 用 `tar` 管道代替 macOS 的 `rsync`（最小安装的发行版没有 rsync，`tar` 一定有）；同样排除 `candidate.yaml`、`good.yaml`、日志、`cache.db`，符号链接原样不跟随 |
| 前置检查 | `/run/systemd/system` 存在（`sd_booted` 的标准判断）、`pkexec` 在 PATH 里；缺哪样就直接报缺哪样，不弹授权框 |
| 不做 | unit 里不加 `ProtectSystem=` 等沙箱选项：内核要建 TUN、改路由与 DNS，没有真机没法确认哪些选项会误伤，`ponytail:` 留给有 Linux 机器之后 |

**未验证的 Linux 风险**（写进报告）：兼容模式下 sing-box 中转以普通用户运行，`auto_detect_interface` 在 Linux 上靠 `SO_BINDTODEVICE`，5.7 之前的内核需要 `CAP_NET_RAW`；失败时 mihomo 规则最前面的 `PROCESS-NAME,sing-box,DIRECT` 兜底仍能避免回环（流量多绕一次 TUN），但没实测。

## 5. Windows **[提]**

| 项 | 值 |
|---|---|
| 服务 | SCM 服务 `CantaBoxTun`，LocalSystem，自动启动，失败后 1 秒、1 秒、5 秒重启（对应 KeepAlive）。可执行文件由 SCM 以 `cantabox-gui.exe service --owner-sid <sid>` 拉起；`service` 子命令在 Windows 上先向 SCM 报到（`windows-service`），报不上（用户手动在命令行里运行）就退出并提示 |
| 目录 | 全部在 `%ProgramFiles%\CantaBox\` 下，布局同 macOS：`bin\` 放 `cantabox-gui.exe`、`mihomo.exe`、`sing-box.exe`，以及两个内核旁边的 `wintun.dll`、`libcronet*.dll`（沿用 Program Files 的默认权限：人人可读、仅管理员可写）；`mihomo\`、`singbox\` 是内核家目录，安装时用 `icacls` 去掉继承、只留 SYSTEM 与 Administrators（里面有配置与控制密钥，其他用户不能读）。**不用 `%ProgramData%`**：标准用户能在那里预先建同名目录并成为属主，属主随时能改回 ACL；Program Files 下标准用户建不了目录，这条路不存在 |
| 管道 | `\\.\pipe\cantabox-gui.service`（点号保证与托盘窗口之间的 `cantabox-gui-<用户名>` 不冲突）。创建时带 DACL：`D:P(A;;GA;;;SY)(A;;GA;;;<安装者 SID>)`——只有 SYSTEM 与安装者能打开，别的用户在 `CreateFile` 时就被系统拒绝（`PermissionDenied` → 托盘显示“服务属于其他用户”）。`interprocess` 默认带 `PIPE_REJECT_REMOTE_CLIENTS` 与首个实例标志。因此 Windows 不再逐连接核对对端身份，ACL 就是校验 |
| 内核随服务一起停 | Windows 不会在父进程死后清子进程，所以服务把内核放进 Job Object（`KILL_ON_JOB_CLOSE`）：服务正常退出、被杀、崩溃，句柄一关内核就被系统终止 |
| 提权 | 托盘起 `powershell.exe -NoProfile -EncodedCommand …`，里面 `Start-Process -Verb RunAs -Wait -PassThru` 再起一个提权的 PowerShell（UAC 框），脚本同样内联（UTF-16LE + Base64），不落文件。提权的那份读不到托盘的 stderr，所以失败信息用退出码传回：`1223` = 用户取消 UAC，`100+n` = 第 n 步失败（步骤表在代码里，Rust 侧据此翻译成中文） |
| 脚本里的字符串 | 路径一律以 Base64 嵌入、在脚本里解码：PowerShell 把 `‘ ’ ‚ ‛` 也当成单引号，转义规则靠不住，Base64 没有这个问题 |
| 安装者 SID | 托盘用 `whoami /user` 取（不引依赖）。要取托盘用户而不是提权后的账户：标准用户在 UAC 里输入管理员密码时，提权进程属于另一个账户 |
| 状态判断 | 服务目录在就算“注册过”，不去问 SCM：状态刷新很频繁，没装服务是多数人的常态，每次起一个 `sc.exe` 不值得。安装脚本先建目录再注册服务、卸载先删服务再删目录，装到一半或卸到一半失败时目录都还在，托盘因此仍给出“卸载 TUN 服务” |
| 依赖（仅 Windows） | `windows-service`（SCM 报到、停止通知）、`windows-sys`（Job Object）、`widestring`（`interprocess` 要 `U16CStr` 来传 SDDL）。三个都不进 macOS/Linux 的构建 |

**已知缺口，记 `ponytail:`**：
- 服务没起来的间隙，同机别的用户可以抢先建同名管道、骗走托盘发来的配置。Unix 上 `/run`、`/var/run` 只有 root 能写所以没有这个问题。升级路径：托盘连上后用 `GetNamedPipeServerProcessId` 核对服务进程属于 SYSTEM。设计 §2 把多用户机器列为非目标，所以本阶段接受。
- 管道不支持超时（`interprocess` 在 Windows 上对 `set_recv_timeout` 返回 `Unsupported`），空闲连接不会被 30 秒断开；能连上的只有 SYSTEM 与安装者。
- 安装脚本里 `Copy-Item` 的目标若恰好是正在运行的托盘自己（应用装在 `%ProgramFiles%\CantaBox\bin\` 时）会失败，打包阶段要一并处理。

## 6. 验证

**在 macOS 上能做的（已做）**：全部单测；`cargo check --all-targets` 对 `x86_64-unknown-linux-gnu`、`x86_64-pc-windows-msvc` 两个目标（`scripts/check-cross.sh`，用桩 pkg-config 与空操作的 C 编译器绕开原生依赖，只做类型检查）；Linux 脚本 `sh -n`；PowerShell 脚本若下载得到 `pwsh` 就用它的解析器检查语法。

**真机项（报告里逐条列出为“未验证”，下次有机器时按这张表过）**：安装/卸载各一次授权框；开关 TUN；`kill -9` 托盘、内核、服务后的恢复；另一个用户连不上；卸载后无残留（Linux：unit、套接字、`/opt/cantabox`、`ip route`、`resolvectl`；Windows：服务、目录、wintun 网卡、`route print`）；内存（托盘 + 服务）。
