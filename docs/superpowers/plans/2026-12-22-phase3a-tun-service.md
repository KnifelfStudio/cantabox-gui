# 第三阶段 3a：macOS TUN 服务 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 装一个 root 的 LaunchDaemon，托盘经套接字让它启动、重载、停止带 TUN 的内核，mihomo、CantaBox、sing-box 三种订阅都能开 TUN。

**Architecture:** 同一个可执行文件新增 `service` 子命令（只做起/重载/停内核，服务端用 `harden` 再次强制覆盖危险字段）。托盘侧 `Kernel` 多一种“由服务运行”的后端，位置由配置内容（`config::wants_tun`）决定，位置变了走现有“停旧起新”路径。安装/卸载靠 osascript 管理员授权。

**Tech Stack:** Rust 2024、现有依赖（`interprocess` 的 `peer_creds`、`serde_json`、`serde_yaml_ng`、`ureq`、`tempfile`）、mihomo 1.19.35、sing-box 1.14.10。**不加新依赖。**

**Spec:** `docs/superpowers/specs/2026-12-22-phase3a-tun-service-design.md`（简称“设计”）；上位文档 `docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`。

## Global Constraints

- 服务目录 `/Library/Application Support/CantaBox/`（root:wheel 0755）：`bin/{cantabox-gui,mihomo,sing-box}`（0755）、`mihomo/`、`singbox/`（内核家目录，0700）。
- plist `/Library/LaunchDaemons/io.cantabox.gui.service.plist`，label `io.cantabox.gui.service`，`ProgramArguments` = `<目录>/bin/cantabox-gui service --owner-uid <uid>`，`RunAtLoad` + `KeepAlive`，stderr → `/var/log/cantabox-gui-service.log`。
- 套接字 `/var/run/cantabox-gui.sock`，chown 给安装者、0600；每个连接再核对 `peer_creds().euid() == owner_uid`，不符不回应直接断开。请求行 ≤ 64 MiB。
- 控制端口与混合端口必须 ≥ 1024；服务只运行 `bin/` 里的内核，`env_clear` 后只设 `HOME`。
- 授权框提示文字：`安装 TUN 服务（常驻系统服务，仅用于启动内核）`；取消 = 设置不变并报错。
- TUN 失败规则：`restore_good` 只接受 `wants_tun(good) == Settings.tun` 的好配置；后台触发的失败不改 `Settings.tun` 也不退回非 TUN；用户点开关失败则把 `Settings.tun` 改回原值再恢复。
- 注释与文档用中文写“为什么”；刻意简化留 `// ponytail:`；单测写在同文件 `#[cfg(test)] mod tests`；真实内核找不到就跳过（同现有写法）。
- 每个任务结束 `cargo fmt && cargo clippy --all-targets && cargo test` 全绿再提交。

## Review Focus

一个人在日常使用里最可能碰上、而设计没明说的情况，每条都有测试落在对应任务里：

1. 路径含空格、引号（`Application Support`、用户目录里的空格）→ 任务 6 `install_script` 引号测试。
2. 套接字文件残留（服务崩溃、重装）与“文件在但没人监听” → 任务 5 `serve_overwrites_stale_socket`、`state_cases`。
3. 超大请求行把 root 进程内存灌爆 → 任务 5 `oversize_request_is_dropped`。
4. 订阅自带的恶意 `tun` 字段（`device`、`file-descriptor`、`auto-redirect`）→ 任务 2、3、4。
5. TUN 开着时服务消失或内核被杀，不能悄悄直连、也不能留孤儿 → 任务 8 `service_down_with_tun_does_not_fall_back`、`tick_restarts_service_kernel`、`orphan_service_kernel_is_stopped_when_run_json_missing`。

## 文件

- 新建 `src/harden.rs`（服务端强制覆盖，纯函数）、`src/service.rs`（协议、服务、客户端、`ServiceState`）、`docs/superpowers/phase3/report-3a.md`。
- 修改 `src/config.rs`、`src/store.rs`、`src/kernel.rs`、`src/engine.rs`、`src/ipc.rs`、`src/macos.rs`、`src/main.rs`、`src/tray.rs`、`ui/tray.slint`、`spikes/relay/run.py`，以及文档（任务 11）。

---

### Task 1: 中转以用户身份运行的验证（手动，最先做）

结果决定协议要不要带“角色”（让服务也托管中转）。失败就停下来回来问用户，不自行扩展协议。

**Files:** Modify `spikes/relay/run.py`

- [ ] **Step 1:** `start_sb` 在环境变量 `RELAY_AS_USER=1` 且以 sudo 运行时，用 `SUDO_UID`/`SUDO_GID` 降权启动 sing-box（`preexec_fn`），并把 `run/` 目录 chown 给该用户。
- [ ] **Step 2:** 告诉用户：要退出 Clash Verge，TUN 用例会接管本机网络约 20 秒/个；得到同意后让用户在提示符里执行 `! sudo RELAY_AS_USER=1 spikes/relay/run.py <case>`，case 依次为 `loop-rule`、`loop-global`、`udp-off-rule`、`udp-on`。
- [ ] **Step 3:** 四个都 PASS：把结果记入 `docs/superpowers/phase3/report-3a.md` 的“实测结论”（新建，先只写这一节），提交。有 FAIL：贴出输出，停下来问用户。

```bash
git add spikes/relay/run.py docs/superpowers/phase3/report-3a.md
git commit -m "spike: relay as unprivileged user under root TUN"
```

### Task 2: `Settings.tun`、`wants_tun`、mihomo 的 TUN 配置

**Files:** Modify `src/store.rs`（`Settings` 加 `pub tun: bool`，默认 false）、`src/config.rs`

**Interfaces:**
- Produces: `pub fn wants_tun(f: crate::kernel::Flavor, body: &str) -> bool`（mihomo：YAML 顶层 `tun.enable == true`；sing-box：JSON `inbounds` 里有 `type == "tun"`；解析失败为 false）。
- 行为：`apply_settings` 在 `s.tun` 为真时按设计 §4.4 写 `tun`，为假时保持现状（订阅自带的 `tun.enable` 强制 false）。

- [ ] **Step 1: 写测试**（`config.rs`）：
  - `tun_on_forces_enable_and_whitelists_keys`：订阅 `tun: {enable: false, auto-route: false, device: utun9, file-descriptor: 3, auto-redirect: true, stack: gvisor, mtu: 1400, dns-hijack: ["any:53"]}`、`Settings{tun:true}` → 输出 `tun.enable/auto-route/auto-detect-interface` 都为 true，`stack == "gvisor"`、`mtu == 1400`、`dns-hijack` 保留，`device`/`file-descriptor`/`auto-redirect` 不存在。
  - `tun_on_without_tun_block_defaults_stack_system`：订阅没有 `tun` → `tun.stack == "system"`。
  - `tun_on_adds_default_dns_only_when_not_enabled`：没有 `dns` → `dns.enable == true`、`enhanced-mode == "fake-ip"`、`fake-ip-range == "198.18.0.1/16"`、`default-nameserver` 与 `nameserver` 都是 `["223.5.5.5"]`；订阅 `dns: {enable: true, enhanced-mode: redir-host}` → 原样不动。
  - `tun_with_relay_prepends_process_rule`：`build_cantabox` 含 naive 节点且 `tun:true` → `rules[0] == "PROCESS-NAME,sing-box,DIRECT"`；`tun:false` 或没有中转节点 → 没有这条。
  - `wants_tun_cases`：mihomo 的 `tun.enable` true/false/缺失，sing-box 有/无 tun 入站，垃圾输入。
  - 现有 `overrides_listeners` 等测试保持通过（`tun:false` 行为不变）。
- [ ] **Step 2:** `cargo test config::` 看到新测试失败。
- [ ] **Step 3:** 实现。`tun` 白名单键：`stack`、`mtu`、`dns-hijack`、`route-address`、`route-exclude-address`、`strict-route`。`PROCESS-NAME` 规则在 `build_cantabox` 里加（那里才知道有没有中转）。
- [ ] **Step 4:** `cargo test config::` 全绿。
- [ ] **Step 5:** 提交 `feat: tun settings and mihomo tun config`。

### Task 3: sing-box 的 TUN 配置与共用的清洗函数

**Files:** Modify `src/config.rs`

**Interfaces:**
- Produces: `pub(crate) fn sanitize_singbox(v: &J) -> Result<Map<String, J>, String>`：现有 `build_singbox` 里 `check_keys`、顶层白名单、`tor`、`endpoints`、`ntp.write_to_system` 那一段原样抽出，`build_singbox` 与 `harden` 共用，行为不变。

- [ ] **Step 1: 写测试**：
  - `singbox_tun_adds_tun_inbound_and_route_flags`：`Settings{tun:true}`，订阅没有入站 → `inbounds` 是 mixed（tag `mixed-in`）加 tun（tag `tun-in`、`auto_route == true`、`address == ["172.19.0.1/30"]`、`stack == "system"`）；`route.auto_detect_interface == true`；`route.rules[0] == {"protocol":"dns","action":"hijack-dns"}`。
  - `singbox_tun_keeps_sub_tag_and_existing_hijack_rule`：订阅 tun 入站 `{tag:"t", stack:"gvisor", mtu:1400, auto_redirect:true}`、`route.rules` 已有 hijack-dns → tun tag 为 `t`、stack/mtu 保留、没有 `auto_redirect`、hijack 规则只有一条、mixed 的 tag 与 `t` 不同。
  - `singbox_tun_off_has_no_tun_inbound`：`tun:false` 且订阅带 tun 入站 → 输出没有 tun 入站（现状）。
  - 现有 `singbox_rejects_*` 测试保持通过。
  - `tun_configs_pass_user_side_check`：`build`（mihomo）与 `build_singbox` 在 `tun:true` 时的输出，写进临时目录后 `kernel::check` 在普通用户下通过（内核找不到则跳过）。若 `sing-box check` 在非 root 下拒绝 tun 入站，就让引擎对 `wants_tun` 的配置跳过用户侧自检（服务端 `Start` 仍会自检），在 `check` 调用处留 `ponytail:` 并把结论写进报告。
- [ ] **Step 2:** `cargo test config::` → 新测试失败。
- [ ] **Step 3:** 抽出 `sanitize_singbox` 并实现 TUN（tun 入站白名单键：`address`、`mtu`、`stack`、`route_address`、`route_exclude_address`、`strict_route`；强制 `type`、`tag`、`auto_route`）。
- [ ] **Step 4:** `cargo test config::` 全部通过。
- [ ] **Step 5:** 提交 `feat: sing-box tun config and shared sanitizer`。

### Task 4: `harden`（服务端强制覆盖）

**Files:** Create `src/harden.rs`；`main.rs` 加 `mod harden;`

**Interfaces:**
- Consumes: `config::sanitize_singbox`、`config::STRIPPED`（改为 `pub(crate)`）。
- Produces: `pub fn harden(f: Flavor, config: &str, port: u16, secret: &str) -> Result<String, String>`，规则见设计 §5。mihomo 只在 `ntp` 已存在时才改它，不新增键；sing-box 入站只允许 `tun` 与 `mixed`，其他类型报错。

- [ ] **Step 1: 写测试**：
  - `mihomo_forces_listeners`：输入含 `external-controller: 0.0.0.0:9090`、`secret: x`、`allow-lan: true`、`bind-address: "*"`、`listeners`、`tunnels`、`dns: {enable: true, listen: 0.0.0.0:53}`、`ntp: {enable: true, write-to-system: true}`、`external-ui: /tmp`、`mixed-port: 7890` → `external-controller == "127.0.0.1:<port>"`、`secret` 为参数值、`allow-lan == false`、`bind-address == "127.0.0.1"`、没有 `listeners`/`tunnels`/`dns.listen`/`external-ui`、`ntp.write-to-system == false`、`dns.enable` 仍为 true。
  - `mihomo_rejects_low_ports_and_escaping_paths`：`mixed-port: 80` 与 `port` 参数 80 → Err 含 `1024`；`proxy-providers`/`rule-providers` 的 `path` 为 `/etc/x`、`../x` → Err；`./providers/a.yaml` → Ok。
  - `mihomo_whitelists_tun`：同任务 2 的恶意 `tun` → 结果没有 `device`/`file-descriptor`/`auto-redirect`。
  - `singbox_rebuilds_inbounds`：入站含 `{type:mixed, listen:"0.0.0.0", listen_port:7890, set_system_proxy:true}` 与 `{type:tun, auto_redirect:true}` → mixed 的 `listen == "127.0.0.1"` 且无 `set_system_proxy`，tun 无 `auto_redirect`；`socks` 入站 → Err；mixed 端口 80 → Err。
  - `singbox_reuses_sanitizer`：`Outbounds` 大写键、`tor` 出站、`tailscale` 端点 → Err；`log.output`、`experimental.clash_api.external_ui`、`cache_file.path` 被去掉；`clash_api` 被强制为 `127.0.0.1:<port>` 与参数密钥。
  - **契约测试** `own_configs_pass_unchanged`：对 `config::build`（`tun` 真/假）、`build_cantabox`（带中转）、`build_singbox`（`tun` 真/假）的输出调用 `harden`，解析后的值与输入相等；`harden(harden(x)) == harden(x)`。保证服务不会拒绝托盘自己生成的配置。
- [ ] **Step 2:** `cargo test harden::` → 新测试失败（`harden` 未定义）。
- [ ] **Step 3:** 实现 `harden`。
- [ ] **Step 4:** `cargo test harden:: config::` → 全部通过。
- [ ] **Step 5:** 提交 `feat: service-side config hardening`。

### Task 5: `service.rs`（协议、服务、客户端、状态）

**Files:** Create `src/service.rs`；Modify `src/kernel.rs`；`main.rs` 加 `mod service;`

**Interfaces:**
- Consumes: `harden::harden`、`kernel::{Kernel, check, free_port, Api}`、`interprocess` 的 `peer_creds`。
- Produces:
  - `pub const PROTO: u32 = 1;`
  - `pub enum Req { Hello, Start{flavor: String, config: String, port: u16, secret: String}, Reload{config: String}, Stop, Status }`（`flavor` 为 `"mihomo"`/`"singbox"`）
  - `pub enum Resp { Ok, Err(String), Hello{proto: u32, version: String}, Started{pid: u32}, Status{running: bool, flavor: Option<String>, pid: u32, port: u16} }`
  - `pub struct Opts { pub socket: PathBuf, pub dir: PathBuf, pub bin_dir: PathBuf, pub owner_uid: u32, pub no_tun: bool }`（`no_tun`：测试用，普通用户建不了 TUN 网卡，起内核前去掉 `tun`；生产恒为 false）
  - `pub fn serve(o: Opts) -> io::Result<()>`（监听后在线程里处理连接就返回）、`pub fn run(o: Opts) -> io::Result<()>`（`serve` 后永久阻塞）、`pub fn call(socket: &Path, req: &Req) -> Result<Resp, String>`
  - `pub enum ServiceState { NotInstalled, Ready, Outdated, OtherUser, Unavailable }`（`Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug`）、`pub fn state(socket: &Path) -> ServiceState`
  - `#[cfg(test)] pub mod testing { pub fn start() -> Option<(tempfile::TempDir, Opts)> }`：用 `CANTABOX_MIHOMO`/`CANTABOX_SINGBOX`（或 `spikes/relay/bin`）所在目录作 `bin_dir`，`owner_uid` 取临时目录属主，找不到内核返回 None。
- `kernel.rs`：`Kernel::spawn` 的命令构造抽成 `pub(crate) fn kernel_command(f: Flavor, bin: &Path, home: &Path, config: &Path, clean_env: bool) -> Command`（`clean_env` 时先 `env_clear()` 再只设 `HOME=<home>`），`Kernel::spawn` 传 false，服务传 true。
- 服务内部：全局一把锁串行处理请求；`Start` = harden → 写 `<dir>/<mihomo|singbox>/candidate.*`（0600）→ `kernel::check` → 停旧 → `Kernel::spawn` → 返回 pid，失败时错误带日志末尾；`Reload` 仅 mihomo：harden → 写候选 → check → 对本机控制接口 `api.reload`。socket 创建后 `chown` 给 `owner_uid`，失败只打印（失败时保持 root 0600，用户连不上，是安全的方向）。

- [ ] **Step 1: 写测试**（普通用户、临时目录、真实内核，找不到就跳过）：
  - `clean_env_leaves_only_home`（`kernel.rs`）：`kernel_command` 对 `/usr/bin/env` 且 `clean_env == true` 运行，标准输出恰好是一行 `HOME=<home>`。
  - `hello_reports_proto`：`Hello` → `proto == PROTO`。
  - `start_status_stop_roundtrip`：`Start`（`config::build` 生成、`no_tun:true`）→ `Started{pid}`；`Status` → `running == true`、`flavor == Some("mihomo")`、`port` 为控制端口；`Api` 应答；`Stop` 后 `Status.running == false` 且 `Api` 不再应答。
  - `start_replaces_running_kernel`：连续两次不同端口的 `Start` → 第一个控制接口不再应答。
  - `reload_mihomo_and_refuse_singbox`：`Reload` 合法配置 → Ok；垃圾配置 → Err 且内核仍应答；sing-box 在跑时 `Reload` → Err。
  - `bad_config_returns_error_and_leaves_nothing`：含 `type: naive` 的 mihomo 配置 → Err 含 `配置自检失败`，`Status.running == false`。
  - `start_rejects_unhardenable_config`：mixed-port 80 → Err，没有进程起来。
  - `non_owner_gets_nothing`：`owner_uid + 1` 起服务，`call(Hello)` 返回 Err（被断开）。
  - `oversize_request_is_dropped`：往套接字写 64 MiB + 1 字节不带换行（写失败可忽略）→ 之后 `Hello` 仍正常。
  - `serve_overwrites_stale_socket`：先在同一路径留一个无人监听的套接字文件，再 `serve` → 成功，`Hello` 正常。
  - `state_cases`：路径不存在 → `NotInstalled`；残留无人监听的文件 → `Unavailable`；权限 0000 的套接字文件 → `OtherUser`；运行中的服务 → `Ready`；另用纯函数 `fn state_of(hello: &Resp) -> ServiceState` 断言 `proto != PROTO` 为 `Outdated`。
- [ ] **Step 2:** `cargo test service:: kernel::tests::clean_env` → 失败。
- [ ] **Step 3:** 实现 `service.rs` 与 `kernel_command`。
- [ ] **Step 4:** 同一命令全部通过。
- [ ] **Step 5:** 提交 `feat: tun service protocol, server and client`。

### Task 6: `service` 子命令与 macOS 安装/卸载

**Files:** Modify `src/main.rs`、`src/macos.rs`

**Interfaces:**
- `main.rs`：`Mode::Service { owner_uid: u32 }`；`parse_mode(&["service","--owner-uid","501"])` → Ok；缺参数或不是数字 → Err；其他未知参数照旧 Err。非 root（`id -u` ≠ 0）运行 `service` 报错退出码 2；root 时 `service::run(Opts{socket: macos::SERVICE_SOCKET, dir: macos::SERVICE_DIR, bin_dir: <dir>/bin, owner_uid, no_tun: false})`。
- `macos.rs`：`pub const SERVICE_DIR`、`SERVICE_SOCKET`、`SERVICE_PLIST`、`SERVICE_LABEL`（值见 Global Constraints）；`pub struct InstallArgs { pub exe: PathBuf, pub mihomo: PathBuf, pub singbox: PathBuf, pub user_mihomo_home: PathBuf, pub uid: u32 }`；`pub fn install_service(a: &InstallArgs) -> Result<(), String>`、`pub fn uninstall_service() -> Result<(), String>`（`osascript -e 'do shell script … with prompt … with administrator privileges'`，用户取消返回 Err）；纯函数 `sh_quote(&str) -> String`、`applescript_quote(&str) -> String`、`launchd_plist(uid: u32) -> String`、`install_script(a: &InstallArgs) -> String`、`uninstall_script() -> String`。非 macOS 平台同签名，返回 `Err("TUN 服务暂只支持 macOS")`。
- 安装脚本依次：`launchctl bootout system/<label>`（忽略失败）→ 建目录与权限 → 复制三个可执行文件到 `bin/` → `rsync` 用户 mihomo 目录（排除 `candidate.yaml`、`good.yaml`、`*.log`、`cache.db`；目录不存在则跳过）到 `mihomo/` → 写 plist（root:wheel 0644）→ `launchctl bootstrap system <plist>`。卸载脚本：`bootout`、删 plist、删目录与套接字。

- [ ] **Step 1: 写测试**：
  - main：`parse_mode_cases` 扩充上面的 Ok/Err 情形。
  - macos：`sh_quote("a b'c") == "'a b'\\''c'"`；`applescript_quote("a\"b\\c") == "a\\\"b\\\\c"`；`launchd_plist(501)` 含 `<string>/Library/Application Support/CantaBox/bin/cantabox-gui</string>`、`<string>--owner-uid</string>`、`<string>501</string>`、`RunAtLoad`、`KeepAlive`、`/var/log/cantabox-gui-service.log`；`install_script` 在 `exe` 为 `/tmp/a b'c/cantabox-gui` 时含 `'/tmp/a b'\''c/cantabox-gui'`、`launchctl bootstrap system`、`--exclude`（`cache.db`、`good.yaml`）；`uninstall_script` 含 `bootout`、plist 路径、套接字路径。
- [ ] **Step 2:** `cargo test macos:: tests::parse_mode` → 失败。
- [ ] **Step 3:** 实现；`main` 里 `Mode::Service` 的非 root 检查与 `service::run` 调用。
- [ ] **Step 4:** 同一命令通过；`cargo run -- service --owner-uid 501` 以普通用户运行应退出码 2 并提示需要 root。
- [ ] **Step 5:** 提交 `feat: service subcommand and macOS installer scripts`。

### Task 7: `Kernel` 的服务后端

**Files:** Modify `src/kernel.rs`

**Interfaces:**
- Consumes: `service::{call, Req, Resp}`。
- Produces（`Kernel` 内部加 `svc: Option<PathBuf>`）：
  - `pub fn spawn_in_service(f: Flavor, socket: &Path, config: &str, p: &RunParams) -> Result<Kernel, String>`（先 `service::state`，非 `Ready` 时返回以 `TUN 服务` 开头、按状态区分的中文错误：未安装 / 没有响应 / 版本过旧请重新开启 TUN 以重装 / 属于其他用户；`Ready` 才发 `Start`）
  - `pub fn in_service(&self) -> bool`
  - `pub fn reload(&self, cand: &Path) -> Result<(), String>`：用户位置 = 现有 `api.reload(cand)`；服务位置 = 读文件发 `Reload`
  - `Kernel::adopt(flavor: Flavor, r: &ProcRef, svc: Option<&Path>) -> Option<Kernel>`（现有调用点补参数）
  - `stop()`：服务位置发 `Stop`，不再用 `kill`；`exited()` 对服务位置沿用“控制接口不应答即退出”。

- [ ] **Step 1: 写测试**（用 `service::testing::start()`）：`service_kernel_spawn_reload_stop`（spawn → `in_service()` → `reload` → `stop` 后 `api.alive()` 为 false）；`adopt_service_kernel_and_stop_via_service`（`mem::forget` 模拟托盘被杀，`adopt(.., Some(socket))` 后 `stop()`，服务 `Status.running == false`）；`spawn_in_service_without_service_reports_it`（套接字不存在、残留无人监听的套接字文件 → 两个 Err 都含 `TUN 服务` 且文字不同）。现有测试补 `adopt` 新参数后保持通过。
- [ ] **Step 2:** `cargo test kernel::` → 新测试失败。
- [ ] **Step 3:** 实现并给现有 `adopt` 调用点补参数。
- [ ] **Step 4:** `cargo test kernel::` 全部通过。
- [ ] **Step 5:** 提交 `feat: kernel runs in service`。

### Task 8: 引擎按位置运行内核

**Files:** Modify `src/engine.rs`、`src/store.rs`（`RunInfo.service: bool`，`#[serde(default)]`）、`src/ipc.rs`（测试里的 `Engine::with` 调用补参数）

**Interfaces:**
- Produces：`pub struct ServiceCfg { pub socket: PathBuf, pub install: Box<dyn Fn() -> Result<(), String> + Send + Sync>, pub uninstall: Box<dyn Fn() -> Result<(), String> + Send + Sync> }`；`ServiceCfg::system(store: &Store, bin: &Result<PathBuf,String>, singbox: &Result<PathBuf,String>) -> ServiceCfg`（`install` 用 `current_exe`、两个内核、`store.mihomo_dir()`、数据目录属主 uid 组 `InstallArgs`，调 `macos::install_service`）；`Engine::with(store, bin, singbox, proxy, svc: ServiceCfg)`；`Engine::new` 用 `system()`。
- `fn start_kernel(&self, f, bin, home, cfg: &Path, p, log) -> Result<Kernel, String>`：读 `cfg` 内容，`config::wants_tun(f, &content)` 为真走 `Kernel::spawn_in_service(f, &self.svc.socket, &content, p)`，否则 `Kernel::spawn`。替换主内核的四处 `Kernel::spawn`（mihomo 起、`apply_singbox`、`restore_singbox`、`restore_good`）；中转 sing-box 的 `Kernel::spawn` 不动。
- `try_apply`/`apply_singbox` 里的 `running` 再加“`kernel.in_service() == s.tun`”；`g.kernel….api.reload(&cand)` 改 `.reload(&cand)`；`persist_run` 写 `service`；`start()` 接管时按 `info.service` 传套接字；接管失败（或没有 run.json）而 `service::state` 为 `Ready` 且 `Status.running` 时发 `Stop` 清孤儿。

- [ ] **Step 1: 写测试**（`engine.rs`，新 helper `t_svc()`：`service::testing::start()` + 指向它的 `ServiceCfg`，`install`/`uninstall` 为空操作，订阅用现有 `GOOD`；`Settings.tun` 直接写进 store，再调 `eng.apply()`）：
  - `tun_kernel_runs_in_service_and_toggle_moves_it`：`tun:true` → 内核 `in_service()`，服务 `Status.pid == kernel.pid()`；`tun:false` 再 `apply` → 不在服务里、服务 `running == false`、混合端口可连。
  - `reload_in_service_keeps_pid`：`tun:true`，订阅改策略组顺序再 `apply` → pid 不变，`now_of` 反映新配置。
  - `adopt_service_kernel_after_tray_killed`：新 `Engine` 同 store 同套接字 `start()` → `in_service()`、pid 相同；`shutdown()` 后服务 `running == false`。
  - `orphan_service_kernel_is_stopped_when_run_json_missing`：删 run.json 后新 `Engine::start()` → 旧 pid 的控制接口不再应答，且服务里只有一个内核在跑。
  - `service_down_with_tun_does_not_fall_back`：`tun:true`、套接字指向不存在 → `apply` Err 含 `TUN 服务`、`status().running == false`、混合端口不可连（没有用户位置的内核起来）、系统代理最后一次调用是 `off`。
  - `tick_restarts_service_kernel`：杀掉服务里内核的进程（`kill -9`）→ `tick()` → 控制接口重新应答（新 pid，仍在服务里）。
  - `restore_good_requires_matching_placement`：磁盘上 `good.yaml` 含 `tun.enable: true` 而 `Settings.tun == false` → `restore_good` 后没有内核在跑。
- [ ] **Step 2:** `cargo test engine::` → 新测试失败。
- [ ] **Step 3:** 实现；`Engine::with` 的现有调用（`engine_with_sb`、`ipc.rs` 测试）补 `ServiceCfg` 参数，非 TUN 测试用空操作的 `ServiceCfg`。
- [ ] **Step 4:** `cargo test engine:: ipc::` 全部通过（现有测试不能回归）。
- [ ] **Step 5:** 提交 `feat: engine places kernel by tun setting`。

### Task 9: `set_tun`、卸载与状态

**Files:** Modify `src/engine.rs`、`src/ipc.rs`

**Interfaces:**
- `Status` 加 `pub tun: bool`（设置值）与 `pub service: ServiceState`；`status()` 在持锁之前调 `service::state`。
- `pub fn set_tun(&self, on: bool) -> Result<(), String>`：`on` 且状态为 `NotInstalled`/`Unavailable`/`Outdated` → 先 `(svc.install)()`（Err 原样返回，设置不变）；`OtherUser` → Err 含 `其他用户` 且不调 install。随后存设置、`apply_locked`；失败则把 `Settings.tun` 改回、内核没在跑就 `restore_good`、在跑就 `after_start`，返回原错误（同 `activate`）。没有激活订阅时只存设置。
- `restore_good`（含 `restore_singbox`）只接受 `wants_tun(flavor, good 内容) == Settings.tun` 的好配置。
- `pub fn uninstall_service(&self) -> Result<(), String>`：先把 `Settings.tun` 写成 false 并 `apply`（失败不阻止卸载），再 `(svc.uninstall)()`。
- `ipc::Req` 加 `SetTun(bool)`、`UninstallService`，`handle` 对应调用。

- [ ] **Step 1: 写测试**：
  - `set_tun_install_cancelled_changes_nothing`：服务不存在、`install` 返回 `Err("用户取消")` → `set_tun(true)` Err，`Settings.tun == false`，原内核 pid 不变。
  - `set_tun_failure_reverts_and_restores_previous`：`install` 为空操作但服务没起来 → Err；`Settings.tun == false`；内核重新在用户位置运行。
  - `set_tun_other_user_refuses_without_installing`：套接字 0000 权限 → Err 含 `其他用户`，`install` 没被调用。
  - `set_tun_on_off_roundtrip`：服务就绪，开 → 在服务里；关 → 回到用户位置。
  - `status_reports_tun_and_service_state`：`status().tun`、`status().service` 随设置与服务状态变化；`status_has_no_secrets` 现有测试保持通过。
  - `uninstall_turns_tun_off_first`：TUN 开着时 `uninstall_service` → `Settings.tun == false`、内核在用户位置、`uninstall` 被调用一次。
  - ipc：`set_tun_over_ipc_reports_error`（服务缺失且 `install` 失败 → `Resp::Err`）。
- [ ] **Step 2:** `cargo test engine:: ipc::` → 新测试失败。
- [ ] **Step 3:** 实现。
- [ ] **Step 4:** 同一命令全部通过。
- [ ] **Step 5:** 提交 `feat: set_tun, uninstall and service state`。

### Task 10: 托盘菜单

**Files:** Modify `ui/tray.slint`、`src/tray.rs`

- [ ] **Step 1:** `TrayApp` 加 `in property <bool> tun;`、`in property <bool> service-installed;`、`callback toggle-tun();`、`callback uninstall-service();`；菜单在“系统代理”后加 `✓ TUN 模式`/`TUN 模式`，在“更新当前订阅”后加“卸载 TUN 服务”（`enabled: root.service-installed`）。
- [ ] **Step 2:** `refresh` 同步 `tun` 与 `service-installed`（`service != NotInstalled`）；`on_toggle_tun` 用现有 `action` 在线程里调 `e.set_tun(!当前值)`（授权框会阻塞，不能在 UI 线程）；`on_uninstall_service` 同理。`tray.rs` 测试里构造 `Status` 的地方补新字段。
- [ ] **Step 3:** `cargo build --release` 通过；`cargo test tray::` 全绿；提交 `feat: tray menu for tun and service`。

### Task 11: 真机验证、报告与文档

**Files:** Modify `docs/superpowers/phase3/report-3a.md`、`docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`、`CLAUDE.md`

- [ ] **Step 1:** `cargo fmt --check && cargo clippy --all-targets && cargo test` 连跑 3 次全绿。
- [ ] **Step 2:** `cargo build --release`。告诉用户：退出 Clash Verge；接下来点托盘“TUN 模式”会弹一次管理员授权框；每个 TUN 测试开始前先说一声。隔离 HOME 起托盘，订阅用用户自己在应用里添加的真实 mihomo 订阅与 `spikes/relay/local.env` 的 naive 服务器。
- [ ] **Step 3:** 按设计 §7 表逐项验证并把结果写进报告：第 1–8 项，另加“服务端 `PUT /configs` 带 `payload` 仍能绕过”（残余风险，已接受）的复测。验证前后各存一份 `netstat -rn` 与 `scutil --dns`。内存用 `scripts/measure.sh` 量托盘与服务两个进程。没有真实 sing-box 订阅就用手写订阅并在报告里标明。
- [ ] **Step 4:** 报告按前几份的结构写（做了什么 / 实测结论 / 已验证 / 未验证 / 已知欠账）。主设计文档：§12 第 3 项拆为 3a 与 3b，§8“已知的剩余风险”换成设计 §6 的实测结论，§7 补套接字位置与对端校验。`CLAUDE.md`：当前进度加 3a 一句，`service` 子命令说明改为“仅 root，由 LaunchDaemon 拉起”。
- [ ] **Step 5:** 提交 `docs: phase 3a report and design updates`。
