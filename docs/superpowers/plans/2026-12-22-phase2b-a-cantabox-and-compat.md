# 第二阶段 2b-A：CantaBox 订阅类型与兼容模式 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 添加订阅时可选 CantaBox 类型；订阅里有 mihomo 不认的节点（`naive`、带 `userkey` 的 snell v4/v5）时自动进入兼容模式：mihomo 为主内核，sing-box 只做本地中转。做完就能用 naive 节点日常使用（不开 TUN）。

**Architecture:** `Engine::try_apply` 仍是唯一入口。CantaBox 类型在“生成候选配置”处多出一步 `relay::split`：把命中表的节点在 mihomo 配置里换成同名 socks5（一律 `udp: true`），同时产出一份 sing-box 配置。sing-box 与 mihomo 共用 `kernel.rs` 的进程管理（`Flavor` 区分二进制、自检与启动参数），sing-box 开 `clash_api`，所以存活检查与接管沿用 mihomo 的做法（控制接口 + 随机密钥）。重载顺序：先起新 sing-box → 重载 mihomo → 停旧 sing-box。

**Tech Stack:** 不加新依赖（`serde_json` 生成 sing-box 配置，`serde_yaml_ng` 改写 Clash 配置，`ureq`、`interprocess` 沿用）。

**Spec:** `docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`（§4 订阅与内核、§5 超集格式、§6 兼容模式、§7 进程结构、§8 订阅地址脱敏、§11 测试、§12 第二阶段）。实测依据：`docs/superpowers/phase1/report.md` §4。

**范围：** 只做 2b-A。sing-box 作为主内核的订阅类型是 2b-B（要把 `Kernel`/`Api` 做成能跑两种主内核），不在内；TUN（第三阶段，含 `PROCESS-NAME,sing-box,DIRECT` 兜底规则，非 TUN 下不会回环，不加）、全局脚本（第五阶段）也不在内。

**本计划自己定的几处（设计没写死，可改）：**
- 本地文件导入：设计 §4 写了，而超集格式目前没有任何面板输出，只能手写文件测，所以这里一并做。订阅地址栏填绝对路径即视为本地文件，更新时重读；不做文件选择对话框。
- sing-box 也开 `experimental.clash_api`（随机端口与密钥），用来判断存活和接管，不再另写 TCP/SOCKS 探测。
- 中转用户名 `n0`、`n1`…（按命中顺序），节点名不进 sing-box 配置。

## Global Constraints

- 单个 crate，不拆 workspace；不加新依赖（CLAUDE.md）。
- 哪些节点交给 sing-box 由**一张表**决定，加协议就加一行（§6）。表：`naive` → sing-box；`snell` 带 `userkey` 且 `version` 为 4 或 5 → sing-box（出站一律写 `version: 4`）；其余（含 snell v6 带 `userkey`）→ mihomo，自检失败按原文报错，不自动转交。
- mihomo 里的中转节点是同名 socks5，**一律 `udp: true`**：`udp: false` 在规则模式会直连泄漏真实 IP（实测，§6、phase1 报告）。sing-box 的 naive 出站默认不开 UDP；仅当节点写了 `udp-over-tcp: true` 才写 `udp_over_tcp: {enabled: true}`。
- sing-box 只开一个 `127.0.0.1` 本地 socks 入站，每个节点一个用户名，`auth_user` 规则对应出站，最后 `{"action":"reject"}`；端口与密码每次启动随机；`route.auto_detect_interface: true`（不写死网卡名）；DNS 服务器取 `proxy-server-nameserver`、`default-nameserver` 中第一个 IP 形式的，都没有用 `223.5.5.5`，并设为 `route.default_domain_resolver`（§6）。
- naive 字段：`sni`→`tls.server_name`（缺省同 `server`，`tls.enabled` 固定 true）；`quic`→`quic`；`congestion-controller`→`quic_congestion_control`；snell `obfs-opts.mode/host`→`obfs_mode/obfs_host`；`port`→`server_port`（§5）。证书一律校验，不提供跳过选项。
- 中转节点写了 `dialer-proxy` 必须报错，不悄悄忽略（§5）。`cantabox` 键大于 1 报“请升级客户端”，不猜着解析；交给 mihomo 前去掉（§5，`config::STRIPPED` 已有）。
- 订阅 UA：CantaBox 类型 `cantabox-gui/<版本>`；mihomo 类型保持 `clash.meta/<内核版本>`，不得含 `cantabox`（§4）。
- 含服务器密码的 sing-box 配置文件 Unix 下 0600；订阅地址与节点密码不出现在日志、报错、套接字返回里；本地文件在界面上只显示“本地文件”（§8）。
- 应用启动用本地保存的上一份订阅；新配置失败换回上一份能用的（§4）。
- 注释写中文“为什么”；刻意简化留 `// ponytail:`；测试在同文件 `mod tests`；需要内核的测试找不到二进制就跳过（现有约定，sing-box 用 `CANTABOX_SINGBOX`，默认 `spikes/relay/bin/sing-box`）。

## Review Focus

- 订阅 `cantabox: 2`（或非整数）：报“请升级客户端”，本地上一份订阅不被覆盖（Task 2、Task 4 测试）。
- 中转端口上的未知用户名、错误密码、无认证：必须被拒；所有中转节点 `udp: true` 且 sing-box 默认不开 UoT，UDP 失败而不是直连（Task 3、Task 4 测试）。
- 订阅含 naive 但找不到 sing-box，或 sing-box 自检失败：整个 apply 报错，已在跑的旧配置继续生效，且不留下新起的 sing-box（Task 4 测试）。
- sing-box 中途退出：看护用新端口重新起 sing-box 并重载 mihomo，mihomo 进程不重启；托盘被杀后重启要同时接管两个内核，只剩 mihomo 时不接管、整体重来（Task 5 测试）。
- 密码与地址不泄漏：窗口拿到的 `Status`/`Subs` 里没有中转密码、没有订阅地址或本地路径；sing-box 配置文件权限 0600（Task 3、Task 4、Task 6 测试）。

## 文件结构

| 文件 | 职责 |
|---|---|
| `src/kernel.rs`（改） | 加 `Flavor`；`find_binary`/`check`/`Kernel::spawn` 按内核种类取二进制、自检参数、启动参数；`adopt` 改吃 `ProcRef` |
| `src/store.rs`（改） | `ProcRef`、`RunInfo.relay`、`singbox_dir()`、`write_private` 公开 |
| `src/subscription.rs`（改） | `check_superset`、本地文件拉取、`cantabox_ua` |
| `src/relay.rs`（新） | 中转表、节点转换、sing-box 配置生成、`split`；纯函数 |
| `src/config.rs`（改） | `build_cantabox` |
| `src/engine.rs`（改） | `kind` 贯穿添加/更新/应用；双内核启停、接管、看护、`Status.compat` |
| `src/ipc.rs`、`src/ui.rs`、`ui/window.slint`、`src/tray.rs`（改） | `AddSub.kind`、类型选择、兼容模式标记 |

---

### Task 1: 内核种类抽象（行为不变的重构）

**Files:** Modify `src/kernel.rs`、`src/store.rs`、`src/engine.rs`（只改调用处）。

**Interfaces:**
- Produces（`kernel.rs`）：
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Flavor { Mihomo, SingBox }`，`impl Flavor { pub fn exe(self) -> &'static str /*mihomo / sing-box，Windows 加 .exe*/; pub fn label(self) -> &'static str /*"mihomo" / "sing-box"，用于报错*/; fn env_var(self) -> &'static str /*CANTABOX_MIHOMO / CANTABOX_SINGBOX*/ }`
  - `pub fn find_binary(f: Flavor, store: &Store) -> Result<PathBuf, String>`（查找顺序不变：环境变量 → 可执行文件同目录 → `<数据目录>/bin`；报错写 `f.label()`）
  - `pub fn check(f: Flavor, bin: &Path, home: &Path, config: &Path) -> Result<(), String>`：mihomo `-t -d home -f config`；sing-box `check -c config -D home`
  - `Kernel::spawn(f: Flavor, bin, home, config, p: &RunParams, log) -> Result<Kernel, String>`：mihomo `-d home -f config`；sing-box `run -c config -D home`；其余逻辑（15 秒等控制接口、失败时停掉并带日志尾部）不变，报错用 `f.label()`
  - `Kernel::adopt(r: &ProcRef) -> Option<Kernel>`；`Kernel::proc_ref(&self) -> ProcRef`（取自 `pid` 与 `api.port/secret`）
- Produces（`store.rs`）：
  - `#[derive(Serialize, Deserialize, Clone, Debug)] pub struct ProcRef { pub pid: u32, pub port: u16, pub secret: String }`
  - `RunInfo` 增加 `#[serde(default)] pub relay: Option<ProcRef>`（旧 `run.json` 仍可读）
  - `Store::singbox_dir() -> PathBuf`（`<dir>/singbox`，建好，同 `mihomo_dir`）；`write_private` 改为 `pub(crate)`

- [ ] **Step 1: 改现有测试使其按新签名编译并保持原断言**（`kernel.rs` 的 `check_rejects_bad_config`、`spawn_reload_stop`、`adopt_after_owner_dropped`，`engine.rs` 里构造 `RunInfo` 的字面量加 `relay: None`）。再加两个新测试（找不到 `sing-box` 时跳过）：
  - `singbox_check_and_spawn`（`kernel.rs`）：配置 `{"log":{"level":"warn"},"experimental":{"clash_api":{"external_controller":"127.0.0.1:<free_port>","secret":"sek"}}}`（如 sing-box 要求至少一个出站，加一个 `direct`）：`check(SingBox, …)` 为 Ok，`Kernel::spawn(SingBox, …)` 后 `api.alive()`，`stop()` 后不再 alive；把配置换成 `{"outbounds":[{"type":"nope"}]}` 时 `check` 为 Err。
  - `find_binary_reports_label`：`CANTABOX_SINGBOX` 指向不存在的路径且别处也没有时，错误文本含 `sing-box` 与 `CANTABOX_SINGBOX`。
- [ ] **Step 2: 运行确认失败** `cargo test kernel::` 预期编译失败。
- [ ] **Step 3: 实现**。`quiet()`、`tail()`、`free_port()`、`Api` 不动；`EXE` 常量改成 `Flavor::exe`。`Engine` 里 `kernel::find_binary(&store)`、`kernel::check(&bin, …)`、`Kernel::spawn(&bin, …)`、`Kernel::adopt(&info)` 全部改为传 `Flavor::Mihomo` / 传 `ProcRef { pid: info.pid, port: info.port, secret: info.secret.clone() }`。
- [ ] **Step 4: 运行** `cargo test` 与 `cargo clippy --all-targets` 预期全绿，行为与 2a 一致。
- [ ] **Step 5: 提交** `git commit -m "refactor: kernel flavor (mihomo / sing-box)"`

---

### Task 2: CantaBox 订阅内容判断、UA、本地文件

**Files:** Modify `src/subscription.rs`。

**Interfaces:**
- Consumes: `relay::check_version`（Task 3 才写；本任务先在 `subscription.rs` 里用私有函数 `superset_version(&serde_yaml_ng::Value) -> Result<(), String>` 实现，Task 3 删掉此处副本改调 `relay::check_version`，签名相同）。
- Produces：
  - `pub const SUPERSET_VERSION: u64 = 1;`
  - `pub fn cantabox_ua() -> String`：`format!("cantabox-gui/{}", env!("CARGO_PKG_VERSION"))`
  - `pub fn check_superset(body: &str) -> Result<(), String>`：与 `check_clash` 相同的内容判断（JSON / 链接列表 / HTML / 不是 Clash），**区别**：含 `naive` 不报错；`cantabox` 键存在时必须是整数且 ≤ `SUPERSET_VERSION`，否则 Err（文案含“请升级客户端”；非整数含“cantabox”）。实现方式：把 `check_clash` 的主体抽成私有 `fn check_common(body) -> Result<Value, String>`，两个公开函数各自加自己的后续检查。
  - `fetch(url, ua, proxy_port)`：`url` 不以 `http://`/`https://` 开头且 `Path::new(url).is_absolute()` 时，读本地文件，返回只有 `body` 的 `Fetched`（其余字段 `None`）；读失败报错里不含完整路径只含文件名。`host_of` 对本地路径返回 `"本地文件"`。

- [ ] **Step 1: 测试**
  - `superset_accepts_naive_and_rejects_future_version`：`check_superset("cantabox: 1\nproxies:\n  - {name: a, type: naive}")` Ok；`"proxies: []"`（无 `cantabox` 键）Ok；`cantabox: 2` Err 且含“请升级客户端”；`cantabox: x` Err；JSON、base64 链接列表、HTML 的报错与 `check_clash` 相同；`check_clash` 对 naive 仍报“请改用 CantaBox 类型”（回归）。
  - `local_file_fetch`：临时目录写 `proxies: []`，`fetch(绝对路径, "ua", None)` 的 `body` 正确；不存在的文件报错且不含目录部分；`host_of(绝对路径) == "本地文件"`。
  - `ua_rules`：`cantabox_ua()` 以 `cantabox-gui/` 开头；`default_ua("1.19.35")` 不含 `cantabox`。
- [ ] **Step 2: 运行确认失败** `cargo test subscription::` 预期编译失败。
- [ ] **Step 3: 实现上述接口**。
- [ ] **Step 4: 运行** `cargo test subscription::` 预期通过。
- [ ] **Step 5: 提交** `git commit -m "feat: cantabox subscription checks, ua and local file import"`

---

### Task 3: 中转表与配置生成（纯函数）

**Files:** Create `src/relay.rs`；Modify `src/config.rs`、`src/subscription.rs`（删私有副本，改调 `relay::check_version`）、`src/main.rs`（`mod relay;`）。

**Interfaces:**
- Consumes: `store::{Settings, random_hex}`、`config::RunParams`、`kernel::free_port`。
- Produces（`relay.rs`）：
  - `pub struct RelayParams { pub port: u16, pub password: String, pub controller_port: u16, pub secret: String }`；`RelayParams::fresh() -> Self`（两个 `free_port()`，两个 `random_hex(16)`）
  - `pub struct Relay { pub singbox_json: String, pub summary: String, pub count: usize }`，`summary` 形如 `"naive ×2、snell ×1"`（按表里出现顺序）
  - `pub fn check_version(root: &serde_yaml_ng::Value) -> Result<(), String>`（`subscription::check_superset` 的版本检查改调它）
  - `pub fn split(root: &mut serde_yaml_ng::Mapping, p: &RelayParams) -> Result<Option<Relay>, String>`：遍历 `proxies`，命中表的节点就地换成 `{name, type: socks5, server: 127.0.0.1, port: p.port, username: "n<i>", password: p.password, udp: true}`（`<i>` 为命中顺序，从 0 起；节点名与位置不变，策略组引用不用改）；无命中返回 `Ok(None)` 且不改动 `root`；命中节点带 `dialer-proxy` 返回 Err（文案含节点名与 `dialer-proxy`）。
  - 表就是一个函数 `fn convert(node: &Mapping) -> Result<Option<(&'static str, serde_json::Value)>, String>`，返回（汇总用名称, sing-box 出站不含 `tag`）；`split` 填 `tag`。
- Produces（`config.rs`）：
  - `pub struct Built { pub mihomo: String, pub relay: Option<Relay> }`
  - `pub fn build_cantabox(sub_yaml: &str, s: &Settings, r: &RunParams, rp: &RelayParams) -> Result<Built, String>`：解析 → `check_version` → `split` → 与 `build` 共用的“写入设置”部分（把 `build` 里 STRIPPED 之后的覆盖逻辑抽成私有 `fn apply_settings(m: &mut Mapping, s, r)`，`build` 行为与测试不变）。

sing-box 配置（`Relay.singbox_json`）形状：`log.level: "warn"`；`inbounds: [{type: socks, tag: in, listen: 127.0.0.1, listen_port: p.port, users: [{username: n<i>, password: p.password}…]}]`；`outbounds`: 各节点出站，`tag` 为 `n<i>`；`route: {auto_detect_interface: true, default_domain_resolver: "phys", rules: [{auth_user: ["n<i>"], action: "route", outbound: "n<i>"}…, {action: "reject"}]}`；`dns.servers: [{type: udp, tag: phys, server: <IP>}]`；`experimental.clash_api: {external_controller: "127.0.0.1:<p.controller_port>", secret: p.secret}`。

- [ ] **Step 1: 测试（`relay.rs` 内，字面量对照 §5 示例；`config.rs` 内加 `build_cantabox` 测试）**
  - `table_rows`：对每一行造一个节点，断言归属：naive → 转；snell `userkey`+`version: 4` / `5` → 转且出站 `version == 4`；snell `userkey`+`version: 6` → 不转；snell 无 `userkey` → 不转；`ss`、`vmess` → 不转；snell 带 `userkey` 但缺 `version` → 不转。
  - `naive_fields`：输入 `{name: 香港 naive, type: naive, server: hk.example.com, port: 443, username: alice, password: secret}` 得出站 `{"type":"naive","tag":"n0","server":"hk.example.com","server_port":443,"username":"alice","password":"secret","tls":{"enabled":true,"server_name":"hk.example.com"}}`（用 `serde_json::Value` 相等比较）；再加 `sni: s.example.com, quic: true, congestion-controller: bbr, udp-over-tcp: true` 得 `tls.server_name == "s.example.com"`、`quic == true`、`quic_congestion_control == "bbr"`、`udp_over_tcp == {"enabled": true}`；不写 `udp-over-tcp` 时出站里没有 `udp_over_tcp` 键。
  - `snell_fields`：`{type: snell, server: jp.example.com, port: 8443, psk: p, userkey: k, version: 5, obfs-opts: {mode: http, host: h.example.com}}` 得 `{"type":"snell","tag":"n0","server":"jp.example.com","server_port":8443,"psk":"p","userkey":"k","version":4,"obfs_mode":"http","obfs_host":"h.example.com"}`。
  - `mihomo_side_is_socks5_udp_true_and_names_kept`：含 2 个命中节点和 1 个 `ss` 节点和引用它们的策略组：`split` 后 `proxies` 顺序与名字不变，命中的两个恰为 `type: socks5, server: 127.0.0.1, port: rp.port, username: n0/n1, udp: true`（**断言每个中转节点的 `udp` 为布尔 true**），`ss` 节点原样，策略组未改；`Relay.summary == "naive ×1、snell ×1"`（按实际构造的数量写断言）、`count == 2`。
  - `no_match_leaves_root_untouched`：只有 `ss` 节点，返回 `None`，`root` 与输入相等。
  - `dialer_proxy_rejected`：命中的 naive 带 `dialer-proxy: x` → Err 含节点名与 `dialer-proxy`；mihomo 能处理的节点带 `dialer-proxy` 不报错。
  - `singbox_shape`：解析 `singbox_json`：入站 `listen == "127.0.0.1"`、`listen_port == rp.port`、`users` 数量与 `count` 相同且密码都是 `rp.password`；`route.rules` 末项为 `{"action":"reject"}`，前面每项 `auth_user` 与 `outbound` 一一对应；`route.auto_detect_interface == true`；`clash_api.external_controller == "127.0.0.1:<rp.controller_port>"` 与 `secret`。
  - `dns_pick`：`proxy-server-nameserver: ["https://dns.example/q", "1.1.1.1"]` → `dns.servers[0].server == "1.1.1.1"`；仅 `default-nameserver: [8.8.8.8]` → `8.8.8.8`；都没有 → `223.5.5.5`；`route.default_domain_resolver == "phys"`。
  - `version_check`（`config.rs`）：`build_cantabox("cantabox: 2\nproxies: []", …)` Err 含“请升级客户端”；`cantabox: 1` 通过且输出里没有 `cantabox` 键；输出 `mixed-port`、`external-controller`、`secret` 等仍被客户端设置覆盖（沿用 `overrides_listeners` 的断言抽样）。
- [ ] **Step 2: 运行确认失败** `cargo test relay:: config::` 预期编译失败。
- [ ] **Step 3: 实现**。端口号 `port`（订阅里是整数）转 `server_port` 时保持整数类型；键缺失的可选字段不写进出站（不写 `null`）；必填字段（`server`、`port`、naive 的 `username`/`password`、snell 的 `psk`）缺失时返回 Err 并带节点名。
- [ ] **Step 4: 运行** `cargo test` 预期全绿。
- [ ] **Step 5: 提交** `git commit -m "feat: relay table and sing-box config generation"`

---

### Task 4: Engine 接入：类型贯穿与兼容模式启停

**Files:** Modify `src/engine.rs`；Test 同文件。

**Interfaces:**
- Consumes: Task 1–3 的全部产出。
- Produces：
  - `Engine::with(store, bin: Result<PathBuf, String>, singbox: Result<PathBuf, String>, proxy: ProxyFn)`（多一个 sing-box 二进制参数；`Engine::new` 用 `find_binary(Flavor::SingBox, …)`，找不到不报错，只有真需要中转时才报）。
  - `Engine::add_sub(&self, name: &str, url: &str, kind: &str, ua: Option<String>) -> Result<String, String>`：`kind` 只接受 `"mihomo"`、`"cantabox"`，其他返回 `Err("未知订阅类型：…")`；内容检查按类型选 `check_clash` / `check_superset`；`ua` 缺省按类型：mihomo 用现有逻辑，cantabox 用 `subscription::cantabox_ua()`。
  - `update_sub` 按已存的 `kind` 选检查与 UA。
  - `Status` 增加 `pub compat: Option<String>`（如 `"naive ×1"`；无兼容模式为 `None`）。
  - `Inner` 增加 `relay: Option<Kernel>`、`compat: Option<String>`。

`try_apply` 对 `kind == "cantabox"` 的行为（`mihomo` 类型行为不变，`kind` 不认识返回 Err）：
1. `RelayParams::fresh()` → `config::build_cantabox`；有中转时：`find_binary` 的错误（找不到 sing-box）直接作为 Err，文案带“订阅含 naive/snell 节点，需要 sing-box”。
2. 写 `mihomo/candidate.yaml`；有中转时写 `singbox/candidate.json`（`store::write_private`，0600）；两个都自检（`Flavor::Mihomo`、`Flavor::SingBox`），任一失败返回 Err，旧状态不动。
3. 有中转时先 `Kernel::spawn(SingBox, …)` 起新 sing-box（日志 `singbox/singbox.log`，每次启动截断，沿用 mihomo 的 ponytail）。
4. mihomo 在跑：`reload`；失败就停掉第 3 步新起的 sing-box，返回 Err（旧的 mihomo 与旧 sing-box 继续用）。mihomo 没在跑：`spawn`，失败时停掉新 sing-box，并按 2a 的做法换回上一份可用配置——可用配置现在是**一对** `good.yaml` + `singbox/good.json`（后者可无）：先起 sing-box（如有），再起 mihomo；抽成私有 `start_pair` 供候选和回退共用。
5. 成功后：停旧 sing-box（若有），`g.relay = 新的或 None`，`g.compat = relay.summary`，把候选升级为 good（无中转时删除 `singbox/good.json`），`persist_run`（含 `relay: g.relay.proc_ref()`）。
6. `shutdown` 同时停两个内核。

- [ ] **Step 1: 测试（`engine.rs` 的 `mod tests`，沿用 `t()`/`serve()` 夹具；夹具里同时找 mihomo 与 sing-box，任一缺失则跳过；`engine_on` 加 sing-box 参数；新增 `const SUPERSET: &str`：含 `cantabox: 1`、一个 `type: naive` 节点 `{name: 香港 naive, server: 127.0.0.1, port: 1, username: u, password: p}`、一个 `direct` 节点、`PROXY` 组含两者、`rules: [MATCH,PROXY]`；新增测试辅助 `socks_auth(port, user, pass) -> bool`：手写 SOCKS5 握手（`05 01 02` → 期望 `05 02`；再发 `01 ulen user plen pass`，回包第二字节为 `00` 才算成功））**
  - `cantabox_naive_enters_compat_mode`：`add_sub("x", url, "cantabox", None)` 成功；`status().running`，`status().compat == Some("naive ×1")`；mihomo `/proxies` 里 `香港 naive` 存在且 `PROXY.all` 含它；中转端口上 `socks_auth(port, "n0", 中转密码)` 为 true，`socks_auth(port, "n9", 密码)`、`socks_auth(port, "n0", "wrong")` 均为 false（端口、密码从 `inner.relay` 的配置文件读，测试内可直接读 `singbox/candidate.json` 或 good.json）。
  - `cantabox_plain_clash_has_no_relay`：订阅是普通 Clash（`GOOD`）时 `compat == None`，`inner.relay.is_none()`，不需要 sing-box 也能跑（用 `Err` 的 sing-box 路径构造引擎）。
  - `missing_singbox_keeps_old_config`：先用 `GOOD` 的 mihomo 订阅跑起来，再用 sing-box 路径为 `Err` 的引擎 `add_sub` 一个 SUPERSET 订阅并 `activate`：返回 Err 含 `sing-box`，原内核仍 alive，`settings.active` 仍是第一个订阅，`singbox/` 下没有残留进程（`ps` 里没有以该目录配置启动的 sing-box；可用 `Kernel::adopt` 不到作为判据——没有 `run.json.relay`）。
  - `singbox_check_failure_keeps_old`：订阅里 naive 节点 `port: 0`（sing-box 自检不过）→ Err，旧配置继续、没有新 sing-box 进程残留。
  - `relay_swapped_on_update_and_stopped_on_switch`：SUPERSET 跑起来记下旧 sing-box 的 `pid`；`update_sub` 后新 `pid` 不同、旧的 `api.alive()` 为 false、mihomo `pid` 不变；再 `activate` 一个普通 mihomo 订阅：`inner.relay.is_none()`、`compat == None`、`singbox/good.json` 不存在、之前的 sing-box 已停。
  - `wrong_superset_version_does_not_overwrite`：`update_sub` 时服务端返回 `cantabox: 2` 的内容：Err 含“请升级客户端”，`store.read_body` 仍是更新前内容。
  - `unknown_kind_rejected`：`add_sub(…, "singbox", …)` 当前返回 Err（2b-B 才开）。
  - `singbox_config_is_0600`（`#[cfg(unix)]`）：运行后 `singbox/good.json` 权限 `& 0o077 == 0`。
  - `status_has_no_secrets`：`serde_json::to_string(&status())` 不含中转密码与中转端口号字段。
- [ ] **Step 2: 运行确认失败** `cargo test engine::` 预期编译失败。
- [ ] **Step 3: 实现**（`Engine::with` 的调用处：`Engine::new`、`ipc.rs` 测试夹具传 `Err("测试里没有 sing-box".into())`、`tray.rs` 的 `Status` 字面量加 `compat: None`；`ipc.rs` 的 `Req::AddSub` 先临时传 `kind: "mihomo"`，Task 6 再接）。
- [ ] **Step 4: 运行** `cargo test` 与 `cargo clippy --all-targets` 预期全绿。
- [ ] **Step 5: 提交** `git commit -m "feat: compat mode apply with sing-box relay"`

---

### Task 5: 接管与看护

**Files:** Modify `src/engine.rs`；Test 同文件。

**行为：**
- `persist_run` 把 `g.relay` 写进 `RunInfo.relay`。
- `start()`：`run.json` 里有 `relay` 时，**两个都接管成功**才算接管；mihomo 接管成功而 sing-box 接管失败（已死、密钥不对），则停掉刚接管的 mihomo（走 `Kernel::stop`），继续走正常的 `apply_locked` 重新起。`run.json` 没有 `relay` 时行为同 2a。
- `tick()`：`healthy` 还要求“`g.relay` 为 `Some` 时没有退出”不成立时，**不重启 mihomo**：mihomo 健康而 sing-box 已退出，直接 `apply_locked`（走重载路径：新 sing-box 新端口 → 重载 mihomo → 停旧）。`apply_locked` 失败且 mihomo 仍在跑时也要设置 `retry_apply_at = now + 60s`，避免每 10 秒重试（2a 只在内核没跑时设置）。
- `// ponytail:` 注释：sing-box 退出只做 60 秒一次的重试，没有指数退避（设计 §6 写“按退避重启”，与 mihomo 的看护同一处升级）。

- [ ] **Step 1: 测试**
  - `adopts_both_kernels_after_tray_killed`：仿 `adopts_running_kernel_after_tray_killed`：SUPERSET 跑起来记下两个 pid，另起一个 `Engine` 调 `start()`，两个 pid 都不变，`status().compat` 仍是 `Some(..)`（接管后 `compat` 要还原：从 `good.json` 重新数中转用户数没有意义，所以在 `RunInfo` 里不存 summary——改为接管后调用一次 `relay::split` 对 `good.yaml` 无法还原时，**把 `compat` 的文本也存进 `RunInfo.compat: Option<String>`（`#[serde(default)]`）**，接管时读回）。
  - `relay_dead_at_start_is_not_adopted`：SUPERSET 跑起来，停掉 sing-box（`inner.relay.as_mut().unwrap().stop()`），再起新 `Engine` `start()`：旧 mihomo 的 `api.alive()` 为 false（已被停），新 `Engine` 里 mihomo 与 sing-box 都 alive 且 pid 与之前不同。
  - `tick_restarts_dead_relay_only`：SUPERSET 跑起来，记 mihomo pid 与 sing-box pid；停 sing-box；`tick()` 后 mihomo pid 不变，sing-box pid 变了且 alive，`socks_auth` 用新配置的端口与密码为 true。
  - `tick_backs_off_after_relay_restart_failure`：停 sing-box 后把 `singbox` 路径改成 `Err`（用另一个 sing-box 路径为 `Err` 的 `Engine` 接管同一个 `run.json` 不好构造——改为直接把 `inner` 里的 `retry_apply_at` 观察）：构造 sing-box 路径 `Err` 的引擎对一个已有 `relay` 的状态 `tick()` 两次，第二次不再调用 `apply`（用 `Status.error` 文案不变与 `retry_apply_at.is_some()` 断言）。
  - `shutdown_stops_both_and_clears_run`：`shutdown()` 后两个 `api.alive()` 都为 false，`store.load_run().is_none()`。
- [ ] **Step 2: 运行确认失败** `cargo test engine::` 预期失败。
- [ ] **Step 3: 实现**；`RunInfo` 加 `#[serde(default)] pub compat: Option<String>`（`store.rs`），`Engine::start` 接管时填回 `g.compat`。
- [ ] **Step 4: 运行** `cargo test` 预期全绿；`cargo clippy --all-targets` 无新警告。
- [ ] **Step 5: 提交** `git commit -m "feat: adopt and supervise relay kernel"`

---

### Task 6: 套接字与界面：类型选择、兼容模式标记

**Files:** Modify `src/ipc.rs`、`src/ui.rs`、`ui/window.slint`。

**Interfaces:**
- `Req::AddSub { name: String, url: String, kind: String, ua: Option<String> }`；`handle` 转给 `e.add_sub(&name, &url, &kind, ua)`。
- `ui/window.slint`：订阅页地址栏旁加 `ComboBox`（model `["mihomo", "CantaBox"]`，默认 mihomo；sing-box 在 2b-B 才加），`callback add-sub(string, string, string)`（名称、地址、类型文本）；`SubRow` 加 `kind: string`，列表行副标题显示 `kind` 前缀（如 `CantaBox · host`）。地址栏占位文字改为“订阅地址或本地文件路径”。
- `ui.rs`：`on_add_sub` 的闭包把类型文本映射为 `"mihomo"` / `"cantabox"`；`load` 里 `status` 文案在 `st.compat` 为 `Some(c)` 时追加 ` · 兼容模式（{c}）`；`SubRow.kind` 填入；`View.key` 要包含 `kind` 与 `compat`，否则界面不刷新。

- [ ] **Step 1: 测试**
  - `ipc.rs`：`add_sub_passes_kind`（引擎没有内核，`AddSub{kind:"singbox"}` 经套接字得 `Resp::Err` 且含“未知订阅类型”——证明类型到达了引擎）；`subs_hide_local_path`：保存一个 `url` 为本地绝对路径的订阅，`Req::Subs` 的返回文本里不含该路径，含“本地文件”。
  - `ui.rs`：把状态文案抽成纯函数 `fn status_text(st: &Status) -> String`，加 `status_text_shows_compat`：`running` 且 `compat: Some("naive ×1")` 时含 `兼容模式（naive ×1）`；`compat: None` 时不含“兼容模式”。
- [ ] **Step 2: 运行确认失败** `cargo test ipc:: ui::` 预期编译失败。
- [ ] **Step 3: 实现**。
- [ ] **Step 4: 运行** `cargo test`、`cargo clippy --all-targets`、`cargo fmt --check`、`cargo build --release` 全部通过；`cargo run -- ui` 能开窗并看到类型下拉框（截图确认中文正常，布局不重叠）。
- [ ] **Step 5: 提交** `git commit -m "feat: subscription kind selector and compat mode marker"`

---

### Task 7: 真实服务器端到端与文档

**Files:** Modify `CLAUDE.md`（进度一句）、`docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`（§12 的 2b 状态）；Create `docs/superpowers/phase2/report-2b-a.md`。

- [ ] **Step 1: 手动端到端（macOS，发布版；凭据只放 `spikes/relay/local.env`，不入库）**：用 `local.env` 里的 naive 与 snell 服务器手写一个超集文件（放在数据目录以外的临时位置，不入库），内容含 `cantabox: 1`、一个 naive 节点、一个 snell v5 带 `userkey` 的节点、一个 `direct` 节点、`PROXY` 组、`MATCH,PROXY`。`CANTABOX_MIHOMO`、`CANTABOX_SINGBOX` 指向 `spikes/relay/bin/`。窗口里选 CantaBox 类型、地址栏填该文件的绝对路径添加。逐项记录结果：
  - 状态栏出现“兼容模式（naive ×1、snell ×1）”；
  - 代理页选中 naive 节点，`curl -x http://127.0.0.1:7890 https://api.ipify.org` 返回服务器 IP；选 snell 节点同理；
  - 规则模式与全局模式各查一次 UDP：`dig @223.5.5.5 example.com`（经系统代理无法走 UDP，用 `spikes/relay` 的抓包思路，在物理网卡上确认没有发往 223.5.5.5 的包）——若本机不便抓包，记为“未验证”，不要写成通过；
  - `kill -9` 托盘后重启：两个内核 pid 不变；`kill -9` sing-box 后约 10 秒恢复，mihomo pid 不变；
  - 订阅地址栏填一个返回 `cantabox: 2` 的本地文件：报“请升级客户端”，原订阅仍在用。
- [ ] **Step 2: 内存**：`scripts/measure.sh` 量托盘（带两个内核运行）、开窗、关窗三个点，记入报告；对比 2a（托盘 14 / 窗口 43 / 关窗 14 MB），关窗后托盘不得明显上升。
- [ ] **Step 3: 写 `report-2b-a.md`**（已验证 / 未验证 / 与计划的偏差 / `grep -rn "ponytail:" src` 新增欠账），更新 `CLAUDE.md` 当前进度（2b-A 完成，下一步 2b-B）与设计文档 §12。
- [ ] **Step 4: 提交** `git commit -m "docs: phase 2b-A report and progress"`

---

## 自检

- **Spec 覆盖**：§4 CantaBox 行（UA、本地文件、类型不符提示、`cantabox` 版本检查）→ Task 2/4；§5 字段对应表与 `dialer-proxy` → Task 3；§6 表、socks5 `udp: true`、auth_user、显式 DNS、重载顺序、sing-box 退出重启 → Task 3/4/5；§7 接管 → Task 5；§8 脱敏与 0600 → Task 2/4/6；§11 “未知用户名被拒”“新配置失败换回上一份” → Task 4。sing-box 订阅类型、TUN 下的 `PROCESS-NAME` 兜底、“日志页合并两边”“连接页只列 mihomo”（后两者属第四阶段界面）不在本计划。
- **有意不做**：文件选择对话框；对 `proxy-providers` 里的超集节点的检测（§5 已声明 v1 不支持）；sing-box 退出的指数退避。
- **签名一致性**：`Engine::with` 四参、`add_sub` 四参（含 `kind`）、`Kernel::adopt(&ProcRef)`、`RelayParams::fresh()`、`Built`、`Relay { singbox_json, summary, count }` 在各任务中一致；`RunInfo` 新增字段 `relay`、`compat` 均 `#[serde(default)]`。
