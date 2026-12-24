# 7b 网络：实现计划

**目标**：做完 `specs/2026-12-24-phase7-verge-parity-design.md` §2（2.1–2.3），不做别的阶段的东西。

**做法**：从下往上。先是纯函数（设置校验、生成配置、`harden`），再是起内核前的端口检查，然后引擎里改端口、开关局域网、恢复备份；系统代理单独一条线（读现状 → 判断 → 看护）；最后界面。每个任务一次提交，先看测试失败再实现。改系统代理的逻辑一律用假命令测，测试不真的对局域网监听。

**涉及文件**：`src/{store,config,harden,kernel,engine,backup,ipc,sysproxy,windows,platform,service,tray}.rs`，`src/ui/{mod,model,settings}.rs`，`ui/{bridge,settings,home}.slint`，`translations/en/LC_MESSAGES/cantabox-gui.po`，`Cargo.toml`（windows-sys 加 `Win32_Networking_WinInet`），两份设计文档、`CLAUDE.md`、`docs/superpowers/phase7/`。

每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；动了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 动手前试出来的（2026-12-24，macOS，mihomo 1.19.35、sing-box 1.14.10，规则全是 REJECT，试完即停）

| 问题 | 结果 |
|---|---|
| mihomo `allow-lan: true` 听在哪 | `bind-address` 写 `"*"` 和 `0.0.0.0` 一样，都听 `[::]`，IPv4、IPv6 全收。有公网 IPv6 地址的机器（开发机就有）等于对公网开了一个没有密码的代理 |
| 能不能挡 | 能。`lan-allowed-ips: [0.0.0.0/0, "::1/128"]` 时，从本机的公网 IPv6 地址连进来被断开，`127.0.0.1`、`::1`、局域网 IPv4 照常。`::1` 要留着：不留的话连接会被接受再断开，用 `localhost` 的程序不会退回 `127.0.0.1` |
| sing-box 听 `0.0.0.0` | 只听 IPv4 |
| 热重载时端口被占 | 照样回 204，只在日志里记一行。TCP 被占时 `/configs` 的端口是 0，**UDP 被占时照报端口号，实际什么都没听**，所以不能靠它判断 |
| 两个端口互换后热重载 | 先绑的那个失败（另一个还占着），同样只记日志 |
| 别的程序听着 `0.0.0.0:P`，我们听 `127.0.0.1:P`，再热重载打开局域网 | mihomo 绑 `[::]:P` 能成功，但此后连 `127.0.0.1:P` 的会到那个程序去。所以开局域网前要连 `0.0.0.0` 和 `[::]` 一起查；自己的内核占着端口时查不了（Linux、UDP 都会撞上自己） |
| `scutil` 一次能读多少 | 从标准输入给几条 `show`，一个进程读完主服务和生效的代理；没网时没有 `PrimaryService` |

KDE 的写法对着源码核过：值是 `http://127.0.0.1 7890`（地址和端口之间是空格，Chromium 的 `proxy_config_service_linux.cc` 专门处理）；`ReversedException`（KDE `kioslave.kcfg`）为真时 `NoProxyFor` 的意思反过来，开的时候要写 `false`；重读信号是 `/KIO/Scheduler` 上的 `org.kde.KIO.Scheduler.reparseSlaveConfiguration`，带一个字符串参数（KDE `kio` 的 `scheduler.cpp`）。

由此定下的，写回设计文档：

- 开局域网时 mihomo 另写 `lan-allowed-ips`，只收 IPv4 和 `::1`，和 sing-box 一致。`harden` 也自己写这一项，不照抄。
- **开关局域网停旧内核起新的，不热重载**：起之前才查得准端口；关的时候已经连进来的设备也才会断。
- 恢复备份换了端口的也停旧起新。备份里任一端口绑不上就三个都保持本机的，不会出现“一半新一半旧”撞在一起。
- 看护系统代理放在单独的线程里，不在 `tick` 里：`gsettings`、`kreadconfig` 要等 D-Bus，卡住了也不能耽误看护内核。间隔仍是 10 秒，每次最多一个 `scutil`。

---

### 任务 1：设置与生成配置（2.2、2.3 的纯函数）

文件：`src/store.rs`、`src/config.rs`

- [x] 测试 `store::tests::port_rules`、`bypass_rules`（表驱动）：混合端口不能是 0，另两个可以；1023 不行、1024 行；两两不同（都是 0 不算相同）。绕过项：`example.com`、`*.corp.example`、`10.8.0.0/16`、`[fd00::1]`、中文域名可以；空、`a;b`、`a,b`、带引号、空格、换行、控制字符、`<-loopback>`（Windows 上会取消“本机不走代理”）、`*`（等于全都不走代理）、254 个字符、101 条不行。`settings_roundtrip_and_defaults` 加：旧文件没有这几个键时 `allow_lan`、`proxy_guard` 关、端口 0、名单空。
- [x] 测试 `config::tests::lan_and_ports`：两种内核 × 局域网开关 × 单独端口开关，核对整组监听字段；订阅自己写的 `allow-lan`、`bind-address`、`lan-allowed-ips`、`lan-disallowed-ips`、`skip-auth-prefixes`、`port`、`socks-port` 一律不算。`singbox_tags_stay_unique`：订阅的入站或端点叫 `http-in`、`mixed-in` 时不重名。
- [x] 实现：

```rust
// store.rs
pub struct Settings { …, pub allow_lan: bool, pub http_port: u16, pub socks_port: u16, pub proxy_guard: bool, pub proxy_bypass: Vec<String> }
/// 本机的三个入口。数值是 `Settings::ports` 里的下标
pub enum PortKind { Mixed, Http, Socks }
impl Settings { pub fn ports(&self) -> [u16; 3]; pub fn set_ports(&mut self, p: [u16; 3]) }
pub fn check_ports(ports: [u16; 3]) -> Result<(), String>
pub fn check_bypass(list: &[String]) -> Result<(), String>
// config.rs：托盘生成配置与服务 `harden` 共用
pub(crate) fn set_listen(m: &mut Mapping, lan: bool)
```

- [x] 提交 `feat: generate configs with LAN access and separate HTTP/SOCKS ports`

### 任务 2：`harden`

文件：`src/harden.rs`、`src/service.rs`（只有注释）、主设计 §8

- [x] 改 `own_configs_pass_unchanged`：`tray_configs` 按 TUN × 局域网 × 单独端口的全部组合生成，两种内核、中转、wireguard 端点、provider 都在里面。先看它因为 `allow-lan` 被改回 `false`、`http` 入站被拒而失败。
- [x] 测试 `lan_is_only_a_boolean`：`allow-lan: "true"`、`1`、`[true]` 都当关；`allow-lan: true` 加 `bind-address: 1.2.3.4`、`lan-allowed-ips: ["::/0"]` 时后两项由服务重写。sing-box 的 `listen` 只有恰好是 `0.0.0.0` 才放行，`::`、`192.168.1.2` 都写回 `127.0.0.1`。端口：三个都过 `user_port`。`http`、`socks`、`mixed` 各至多一个。
- [x] 实现：`port`、`socks-port` 从“删掉”改成“校验后留下”；入站分支按类型合并成一条。
- [x] `PROTO` 仍是 6，注释写全。
- [x] 提交 `feat: let the service pass LAN access and the extra ports`

### 任务 3：起内核前查全部入口

文件：`src/config.rs`（`entry_port` → `entries`）、`src/kernel.rs`

- [x] 测试 `config::tests::entries_cases`：两种内核各自解出（端口, 要不要 UDP, 是不是对局域网）。`kernel::tests::lan_ports_are_checked_on_every_address`（Unix）：占住 `[::1]:P` 的 UDP，只听本机时算空闲，开局域网时算被占。`engine::tests::busy_port_is_an_error_for_both_kernels`：把现有的混合端口测试扩到 HTTP 端口。
- [x] 实现：`port_taken(port, udp, lan)`；`lan` 时连 `::1` 一起查，再各连一下。别的程序听着 `0.0.0.0` 时 macOS 照样让绑 `127.0.0.1`，只有连一下看得出来；不去绑 `0.0.0.0` 试，系统防火墙会替托盘弹框。没有 IPv6 的机器绑 `::1` 会报别的错，只有“已被占用”“没有权限”（Windows 的保留端口）才算。
- [x] 提交 `feat: check every local port before starting a core`

### 任务 4：引擎里改端口、开关局域网、恢复备份

文件：`src/engine.rs`、`src/backup.rs`、`src/ipc.rs`、`src/ui/settings.rs`（调用处跟着改名）

- [x] 测试（真内核，只听本机）：`mixed_port_change` 改用 `set_port`；`extra_ports`：开、换、关，和别的端口相同被拒，被占被拒，应用失败换回，都不动系统代理。
- [x] 测试 `allow_lan_restarts_the_kernel`（Unix）：内核换成一个脚本，起之前把配置里的 `allow-lan: true` 改回 `false` 再交给真内核，测试就不会真的对局域网监听。断言进程换了、可用配置里是开的；订阅改坏后开关失败，设置和内核都回原样。
- [x] 测试 `backup`：`parse` 拒绝端口相同、特权端口、坏的绕过项；备份里 `allow_lan: true` 恢复后仍是本机的关。引擎侧 `restore_…`：备份的 HTTP 端口被占时三个端口都保持本机的；两个端口互换的备份恢复后两个都在听；应用失败时端口和系统代理都还指着在跑的那个。
- [x] 实现：

```rust
pub fn set_port(&self, kind: PortKind, port: u16) -> Result<(), String>
pub fn set_allow_lan(&self, on: bool) -> Result<(), String>
/// 应用刚存下的设置；失败就改回去、恢复原来的内核。`set_tun`、`set_port`、`set_allow_lan` 共用
fn apply_or_revert(&self, g: &mut Inner, revert: impl FnOnce(&mut Settings)) -> Result<(), String>
```

- [x] 提交 `feat: switch LAN access and the HTTP/SOCKS ports at runtime`

### 任务 5：系统代理——名单、KDE、读现状

文件：`src/sysproxy.rs`、`src/windows.rs`、`Cargo.toml`

- [x] 测试（全用假命令）：
  - 现有的 macOS、GNOME 测试加上绕过名单：缺省的一直在，用户的接在后面。
  - `kde_cases`：开写哪些键、最后才写 `ProxyType`、发信号；`kwriteconfig6` 跑不起来换 `5`，都没有报错；信号发不出去不算失败；关的时候只关还指着我们的，读不出来的照关。
  - `macos_state`：真 `scutil` 的样本（开着、关着、没网、`__SCOPED__` 里才有代理、只有 IPv6 主服务）。
  - `watch_cases`：主服务没变 + 不是我们 + 没开防篡改 → 不动；变了 → 重设；开了防篡改 → 重设；是我们 → 不动；1 分钟内第 4 次 → 停手；隔开 1 分钟以上的不算。
- [x] 实现：

```rust
pub fn set(port: u16, on: bool, bypass: &[String]) -> Result<(), String>
/// 生效的系统代理。`primary` 是 macOS 的主网络服务，别的平台恒为空
pub struct Now { pub primary: String, pub ours: bool }
/// 没网、读不出来是 None。`guard` 关着时只有 macOS 要读（跟随网络变化）
pub fn now(port: u16, guard: bool) -> Option<Now>
#[derive(Default)] pub struct Watch { … }
impl Watch { pub fn check(&mut self, now: &Now, guard: bool, at: Instant) -> bool }
```

  Windows：设完调 `InternetSetOptionW`（`SETTINGS_CHANGED`、`REFRESH`）。
- [x] 提交 `feat: support KDE, extra bypass entries and reading the system proxy state`

### 任务 6：看护系统代理

文件：`src/engine.rs`、`src/ipc.rs`、`src/tray.rs`

- [x] 测试：`dev_instance_never_touches_the_machine` 加“读现状”也不碰本机、恒为 None。`watch_proxy_cases`（真内核 + 假的系统代理）：系统代理关着、开发实例、已停手时不读；换网络重设一次；防篡改；停手后 `status().proxy_error` 有说明，再拨开关重新计数。`proxy_bypass_reapplies`：开着时改名单立即重设，坏的名单不落盘。
- [x] 实现：

```rust
/// 系统代理怎么设、现在是什么样
pub struct ProxyCtl { pub set: Box<dyn Fn(u16, bool, &[String]) -> Result<(), String> + Send + Sync>,
                      pub now: Box<dyn Fn(u16, bool) -> Option<sysproxy::Now> + Send + Sync> }
pub fn watch_proxy(&self); pub fn set_proxy_guard(&self, on: bool); pub fn set_proxy_bypass(&self, list: Vec<String>)
```

  读在引擎锁外。托盘单独起一个线程每 10 秒调一次。
- [x] 提交 `feat: keep the system proxy in place across network changes`

### 任务 7：界面

文件：`ui/{bridge,settings,home}.slint`、`src/ui/{mod,model,settings}.rs`、`src/platform.rs`、`.po`

- [x] 测试 `model::tests::parse_port_cases`（可关的端口：空和 0 是关）、`split_bypass_cases`（逗号、中文逗号、空格、换行都能分）、`platform::tests::lan_addrs_skip_tunnels`（纯函数筛：回环、链路本地、TUN、容器网桥、虚拟机网桥不要）。
- [x] 三个端口共用一个 `PortRow` 组件；新卡片“系统代理”（防篡改、绕过名单）；局域网开关写明没有密码，打开后显示 `地址:端口`。首页系统代理那行、托盘状态行显示停手说明。
- [x] 提交 `feat: network settings for LAN access, ports and the system proxy`

### 任务 8：验证与收尾

- [x] 开发实例里看、点一遍：中英文、亮暗色、最小宽度、键盘焦点；局域网开关在开发实例里只在 REJECT 订阅上短暂打开，核对监听地址后立刻关。前后各记一次 `networksetup -get…`、`scutil --dns`、正在用的内核 pid，确认没变。
- [x] `machine-checklist.md` 加真机项目；报告 `phase7/report-7b.md`；`CLAUDE.md` 进度与模块说明；设计文档 §2、主设计 §4、§8、§9。
- [x] 提交 `docs: report phase 7b`
